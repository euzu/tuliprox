use super::{
    archive::{guide_day_window, max_back_days, stepped_day, PastProgramme, DAY_SECS},
    archive_player::{refresh_moment, ChannelPlayer},
    channels::{
        channel_stepped, favourites_page_to_live_page, initial_live_group, search_in_page, show_favourites_group,
        total_live_count, ChannelAction, ChannelList, ChannelStep, Guide, GuideWindow, LiveGroup, Page,
    },
    controls::{action_for_key, KeyGuard, PlayerAction},
    favourites::{use_live_favourites_count, FavouriteButton, WebFavouritesContext},
    guide_panel::programme_range,
    home::running_programme,
    media, search_query_from_request,
    stage::ChannelChosen,
};
use crate::{
    app::components::{
        collapse_panel::CollapsePanel, menu_item::MenuItem, music::library::InfiniteScrollTrigger, playlist::EpgGrid,
        LoadingIndicator, NoContent, Search, SplitPane, TextButton,
    },
    hooks::{is_text_input_focused, use_key_down},
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{WebFavouritesService, WebLiveService},
    utils::{get_local_storage_item, set_local_storage_item},
};
#[cfg(not(target_arch = "wasm32"))]
use chrono::TimeZone;
use gloo_timers::callback::Timeout;
use shared::model::{
    PlayerFavouriteKind, SearchRequest, UserLiveChannelDto, UserLiveGroupDto, UserLiveGuideChannelDto,
    UserLiveGuideProgrammeDto,
};
use std::rc::Rc;
use wasm_bindgen::JsCast;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;
use web_sys::KeyboardEvent;
use yew::{platform::spawn_local, prelude::*};

const GUIDE_KEY: &str = "tp-web-live-guide";
const TOOLS_KEY: &str = "tp-web-live-tools";
/// `$mobile-breakpoint` of the styles.
const PHONE_WIDTH: f64 = 780.0;
/// Until the unfolded panel is drawn.
const UNFOLD_MS: u32 = 50;

/// Whether search and guide buttons start open. A phone needs the room for the channels until the user opens them.
fn tools_open_at_start(stored: Option<&str>, width: Option<f64>) -> bool {
    stored.map_or_else(|| width.is_none_or(|width| width > PHONE_WIDTH), |value| value == "1")
}

/// What the panel holds, and the day of the guide when it is not today: folded, nothing else tells it.
fn tools_title(names: &[String], day: Option<&str>) -> String {
    names.iter().map(String::as_str).chain(day).collect::<Vec<_>>().join(", ")
}

/// The time the guide of a group covers. The favourites are listed without programmes.
fn guide_window(shown: bool, group: &LiveGroup) -> Option<GuideWindow> { guide_window_day(shown, group, 0) }

/// The window of the shown guide day (`0` is today, negative are past days).
fn guide_window_day(shown: bool, group: &LiveGroup, day: i64) -> Option<GuideWindow> {
    let now = chrono::Utc::now().timestamp();
    (shown && *group != LiveGroup::Favourites).then_some(guide_day_window(now, day))
}

/// Largest archive limit seen for the current group. A day step reloads the first page
/// only, so a smaller page must not shrink it; another group starts from its own channels.
fn update_known_back_days(
    known_group: &mut Option<LiveGroup>,
    known: &mut Option<i64>,
    group: &Option<LiveGroup>,
    days: impl IntoIterator<Item = Option<u32>>,
    has_items: bool,
) -> i64 {
    if *known_group != *group {
        *known_group = group.clone();
        *known = None;
    }
    if has_items {
        let fresh = max_back_days(days);
        *known = Some(known.map_or(fresh, |value| value.max(fresh)));
    }
    known.unwrap_or(1)
}

/// A day in the active language. Outside the browser there is no locale machinery.
#[allow(clippy::cast_precision_loss)]
fn format_guide_date(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_date_string(locale, &JsValue::UNDEFINED).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        chrono::Local.timestamp_opt(ts, 0).single().map_or_else(String::new, |time| time.format("%Y-%m-%d").to_string())
    }
}

/// A day and time in the active language, for the title of a past programme.
#[allow(clippy::cast_precision_loss)]
fn format_guide_datetime(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_string(locale, &JsValue::UNDEFINED).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        shared::utils::unix_ts_to_str(ts).unwrap_or_default()
    }
}

/// What clicking a channel does with the playback and the guide line below the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectOutcome {
    /// The channel already plays: playback and guide stay, a past programme ends.
    KeepPlaying,
    /// Another channel starts, its guide line is asked for again.
    Restart,
}

fn select_outcome(playing_id: Option<u32>, clicked_id: u32) -> SelectOutcome {
    if playing_id == Some(clicked_id) {
        SelectOutcome::KeepPlaying
    } else {
        SelectOutcome::Restart
    }
}

/// How long until the running programme line must be drawn again, at most a minute.
fn line_delay_ms(programmes: &[UserLiveGuideProgrammeDto], now: i64) -> u32 {
    const MAX_DELAY_MS: u32 = 60_000;
    refresh_moment(programmes, now).map_or(MAX_DELAY_MS, |at| {
        u32::try_from(at.saturating_sub(now).saturating_mul(1000)).unwrap_or(MAX_DELAY_MS).clamp(250, MAX_DELAY_MS)
    })
}

/// The channel a page key chooses while nothing plays; the stage owns the keys once a channel plays.
fn channel_for_key(
    items: &[Rc<UserLiveChannelDto>],
    playing_id: Option<u32>,
    action: Option<PlayerAction>,
) -> Option<Rc<UserLiveChannelDto>> {
    if playing_id.is_some() {
        return None;
    }
    let step = match action {
        Some(PlayerAction::ChannelUp) => ChannelStep::Up,
        Some(PlayerAction::ChannelDown) => ChannelStep::Down,
        _ => return None,
    };
    channel_stepped(items, None, step)
}

#[derive(Debug, Clone, PartialEq)]
enum Groups {
    Loading,
    Failed,
    Loaded(Rc<Vec<UserLiveGroupDto>>),
}

/// The name of the open group, for the heading and the full screen picker.
fn group_label(group: &Option<LiveGroup>, translate: &YewI18n) -> String {
    match group {
        Some(LiveGroup::All) => translate.t("LABEL.ALL"),
        Some(LiveGroup::Favourites) => translate.t("LABEL.FAVOURITES"),
        Some(LiveGroup::Named(name)) => name.to_string(),
        None => translate.t("LABEL.WEB_PLAYER_GROUP"),
    }
}

#[derive(Properties, PartialEq)]
struct GroupMenuProps {
    groups: Rc<Vec<UserLiveGroupDto>>,
    total_count: usize,
    favourites_count: usize,
    open: Option<LiveGroup>,
    on_open: Callback<LiveGroup>,
}

#[component]
fn GroupMenu(props: &GroupMenuProps) -> Html {
    let translate = use_translation();
    let on_open_named = props.on_open.reform(|(name, _): (String, MouseEvent)| LiveGroup::Named(Rc::from(name)));
    let on_open_all = props.on_open.reform(|(_, _): (String, MouseEvent)| LiveGroup::All);
    let on_open_favourites = props.on_open.reform(|(_, _): (String, MouseEvent)| LiveGroup::Favourites);

    html! {
        <>
            <MenuItem
                key="__all__"
                name="__all__"
                label={translate.t("LABEL.ALL")}
                class={if props.open == Some(LiveGroup::All) { "active" } else { "" }}
                trailing={html! { <span class="tp__web-live__count">{ props.total_count }</span> }}
                onclick={on_open_all}
            />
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
                        key={format!("group:{}", group.name)}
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
    let chosen = use_context::<ChannelChosen>();
    let on_select = use_callback((props.on_select.clone(), chosen), |channel, (on_select, chosen)| {
        on_select.emit(channel);
        if let Some(ChannelChosen(close)) = chosen {
            close.emit(());
        }
    });
    html! {
        <>
            { for list.items.iter().map(|channel| html! {
                <ChannelRow
                    key={channel.virtual_id}
                    channel={Rc::clone(channel)}
                    active={props.playing == Some(channel.virtual_id)}
                    on_select={on_select.clone()}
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
    on_archive: Callback<PastProgramme>,
    resize_tick: u64,
    now_tick: u64,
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
    let on_archive_cb = {
        let current = Rc::clone(&current);
        use_callback(props.on_archive.clone(), move |(key, idx): (usize, usize), on_archive| {
            let programme = {
                let borrowed = current.borrow();
                let Some(list) = borrowed.as_ref() else { return };
                let (Some(channel), Some(programme)) = (
                    list.items.get(key).cloned(),
                    list.guide
                        .as_ref()
                        .and_then(|guide| guide.model.0.channels.get(key))
                        .and_then(|channel| channel.programmes.get(idx)),
                ) else {
                    return;
                };
                PastProgramme {
                    channel,
                    title: programme.title.to_string(),
                    start_ts: programme.start,
                    stop_ts: programme.stop,
                }
            };
            on_archive.emit(programme);
        })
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
                on_archive={Some(on_archive_cb)}
                {active}
                on_end={Some(on_end)}
                resize_tick={props.resize_tick}
                now_tick={props.now_tick}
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
    let locale = use_active_locale();
    let fav_ctx = use_context::<WebFavouritesContext>();
    let live_favourites_count = use_live_favourites_count();
    let service = use_memo((), |()| WebLiveService::new());
    let fav_service = use_memo((), |()| WebFavouritesService::new());
    let groups = use_state(|| Groups::Loading);
    let attempt = use_state(|| 0_u32);
    let list = use_reducer(ChannelList::default);
    let playing = use_state(|| None::<Rc<UserLiveChannelDto>>);
    let tools_open = use_state(|| {
        let width = web_sys::window().and_then(|window| window.inner_width().ok()?.as_f64());
        tools_open_at_start(get_local_storage_item(TOOLS_KEY).as_deref(), width)
    });
    let guide_shown = use_state(|| get_local_storage_item(GUIDE_KEY).is_some_and(|value| value == "1"));
    let guide_day = use_state(|| 0_i64);
    let groups_expanded = use_state(|| false);
    let known_back_days = use_mut_ref(|| (None::<LiveGroup>, None::<i64>));
    let past = use_state(|| None::<PastProgramme>);
    // The guide of the playing channel, for the running programme below the picture.
    let channel_guide = use_state(|| None::<Rc<UserLiveGuideChannelDto>>);
    let resize_tick = use_state(|| 0_u64);
    let now_tick = use_state(|| 0_u64);
    // Draws the running programme line again when the running programme ends.
    let line_tick = use_state(|| 0_u64);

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
                    let search = request.search.as_deref();
                    let page = match (&request.group, request.window) {
                        (LiveGroup::Favourites, _) => {
                            let page = fav_service.list(Some(PlayerFavouriteKind::Live), request.offset).await;
                            page.map(|page| {
                                page.map(|page| search_in_page(favourites_page_to_live_page(page), search))
                                    .map(Page::Channels)
                            })
                        }
                        (LiveGroup::All, Some(window)) => service
                            .guide(None, search, None, request.offset, window)
                            .await
                            .map(|page| page.map(Page::Guide)),
                        (LiveGroup::All, None) => {
                            service.channels(None, search, request.offset).await.map(|page| page.map(Page::Channels))
                        }
                        (LiveGroup::Named(name), Some(window)) => service
                            .guide(Some(name), search, None, request.offset, window)
                            .await
                            .map(|page| page.map(Page::Guide)),
                        (LiveGroup::Named(name), None) => service
                            .channels(Some(name), search, request.offset)
                            .await
                            .map(|page| page.map(Page::Channels)),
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
        let (list, guide_day, guide_shown) = (list.clone(), guide_day.clone(), guide_shown.clone());
        Callback::from(move |group: LiveGroup| {
            // A new group starts at today; the open one keeps its shown day.
            if list.group.as_ref() != Some(&group) {
                guide_day.set(0);
            }
            let window = guide_window(*guide_shown, &group);
            list.dispatch(ChannelAction::Open(group, window));
        })
    };
    let on_guide = {
        let (list, guide_shown, guide_day) = (list.clone(), guide_shown.clone(), guide_day.clone());
        Callback::from(move |_: String| {
            let shown = !*guide_shown;
            set_local_storage_item(GUIDE_KEY, if shown { "1" } else { "0" });
            guide_shown.set(shown);
            if let Some(group) = list.group.clone() {
                let window = guide_window_day(shown, &group, *guide_day);
                list.dispatch(ChannelAction::Open(group, window));
            }
        })
    };
    let on_resize = {
        let resize_tick = resize_tick.clone();
        Callback::from(move |_: f64| resize_tick.set(resize_tick.wrapping_add(1)))
    };
    let on_search = {
        let list = list.clone();
        Callback::from(move |request: SearchRequest| {
            let next = search_query_from_request(&request);
            list.dispatch(ChannelAction::Search(next));
        })
    };
    let on_programmes = {
        let channel_guide = channel_guide.setter();
        Callback::from(move |guide: Option<Rc<UserLiveGuideChannelDto>>| channel_guide.set(guide))
    };
    let on_stopped = {
        let (playing, past, channel_guide) = (playing.setter(), past.setter(), channel_guide.setter());
        Callback::from(move |()| {
            past.set(None);
            channel_guide.set(None);
            playing.set(None);
        })
    };
    let playing_id = playing.as_ref().map(|channel| channel.virtual_id);
    let on_select = {
        let playing = playing.setter();
        let past = past.setter();
        let channel_guide = channel_guide.setter();
        use_callback(playing_id, move |channel: Rc<UserLiveChannelDto>, current| {
            // Clicking the playing channel ends a past programme, but keeps playback and guide.
            past.set(None);
            if select_outcome(*current, channel.virtual_id) == SelectOutcome::Restart {
                channel_guide.set(None);
                playing.set(Some(channel));
            }
        })
    };
    let on_archive = {
        let playing = playing.setter();
        let past = past.setter();
        use_callback((), move |programme: PastProgramme, ()| {
            playing.set(Some(programme.channel.clone()));
            past.set(Some(programme));
        })
    };
    {
        use_effect_with(playing_id, move |channel_id| {
            if let Some(channel_id) = channel_id {
                media::scroll_channel_into_view(*channel_id);
            }
            || ()
        });
    }
    // Without a chosen channel there is no stage for the keys; the first or last channel answers.
    let key_current = use_mut_ref(|| None::<(Vec<Rc<UserLiveChannelDto>>, Callback<Rc<UserLiveChannelDto>>)>);
    *key_current.borrow_mut() = Some((list.items.clone(), on_select.clone()));
    {
        let key_current = key_current.clone();
        use_key_down(playing_id, move |event: &KeyboardEvent| {
            let guard = KeyGuard::of(event, true, false);
            let action = action_for_key(&event.key(), guard);
            let found = {
                let borrowed = key_current.borrow();
                borrowed.as_ref().and_then(|(items, on_select)| {
                    channel_for_key(items, playing_id, action).map(|channel| (channel, on_select.clone()))
                })
            };
            if let Some((channel, on_select)) = found {
                event.prevent_default();
                on_select.emit(channel);
            }
        });
    }
    {
        // The search takes `/` itself, but a folded field cannot get the focus.
        let tools_open = tools_open.clone();
        use_key_down(*tools_open, move |event: &KeyboardEvent| {
            if !*tools_open && event.key() == "/" && !is_text_input_focused(event) {
                event.prevent_default();
                tools_open.set(true);
                Timeout::new(UNFOLD_MS, || {
                    let field = web_sys::window()
                        .and_then(|window| window.document())
                        .and_then(|document| document.query_selector(".tp__web-live__search input").ok().flatten())
                        .and_then(|field| field.dyn_into::<web_sys::HtmlElement>().ok());
                    if let Some(field) = field {
                        let _ = field.focus();
                    }
                })
                .forget();
            }
        });
    }
    {
        // One timer aimed at the end of the running programme, so its line changes by itself.
        let guide = (*channel_guide).clone();
        let tick = *line_tick;
        let line_tick = line_tick.clone();
        use_effect_with((guide, tick), move |(guide, count)| {
            let count = *count;
            let timer = guide.as_ref().map(|guide| {
                let delay = line_delay_ms(&guide.programmes, chrono::Utc::now().timestamp());
                Timeout::new(delay, move || line_tick.set(count.wrapping_add(1)))
            });
            move || drop(timer)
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

    // The stage steps with its buttons, its keys and a swipe through this one callback.
    let on_channel_step = {
        let (items, current, on_select) = (list.items.clone(), playing_id, on_select.clone());
        Callback::from(move |step: ChannelStep| {
            if let Some(channel) = channel_stepped(&items, current, step) {
                on_select.emit(channel);
            }
        })
    };
    let max_back = {
        let mut known = known_back_days.borrow_mut();
        let (known_group, known_days) = &mut *known;
        update_known_back_days(
            known_group,
            known_days,
            &list.group,
            list.items.iter().map(|channel| channel.catchup_days),
            !list.items.is_empty(),
        )
    };
    let on_day_step = {
        let (guide_day, list) = (guide_day.clone(), list.clone());
        Callback::from(move |name: String| {
            let step = if name == "next-day" { 1 } else { -1 };
            let next = stepped_day(*guide_day, step, max_back);
            if next != *guide_day {
                guide_day.set(next);
                let window = guide_day_window(chrono::Utc::now().timestamp(), next);
                list.dispatch(ChannelAction::Day(window));
            }
        })
    };
    let on_now = {
        let (guide_day, now_tick, list) = (guide_day.clone(), now_tick.clone(), list.clone());
        Callback::from(move |_: String| {
            if *guide_day == 0 {
                now_tick.set(now_tick.wrapping_add(1));
                return;
            }
            guide_day.set(0);
            let window = guide_day_window(chrono::Utc::now().timestamp(), 0);
            list.dispatch(ChannelAction::Day(window));
        })
    };
    let shown_ts = chrono::Utc::now().timestamp().saturating_add(guide_day.saturating_mul(DAY_SECS));
    let day_label =
        if *guide_day == 0 { translate.t("LABEL.WEB_PLAYER_TODAY") } else { format_guide_date(shown_ts, &locale.code) };
    let title = past.as_ref().map(|programme| {
        let past = past.clone();
        let when = format_guide_datetime(programme.start_ts, &locale.code);
        html! {
            <>
                <h2>{ &programme.title }</h2>
                <span>{ format!("{} - {when}", programme.channel.name) }</span>
                <TextButton
                    name="back-to-live"
                    icon="Live"
                    title={translate.t("LABEL.WEB_PLAYER_BACK_TO_LIVE")}
                    onclick={Callback::from(move |_: String| past.set(None))}
                />
            </>
        }
    });
    let group_key = list.group.as_ref().map(LiveGroup::key).unwrap_or_default();
    let picture = match &*playing {
        Some(channel) => {
            // The group list is inline instead of a popup: a popup portals into the body, which
            // full screen does not draw. Collapsed it only names the open group.
            let current_group = group_label(&list.group, &translate);
            let on_toggle_groups = {
                let expanded = groups_expanded.clone();
                Callback::from(move |_: String| expanded.set(!*expanded))
            };
            let on_open_group = {
                let (on_open, expanded) = (on_open.clone(), groups_expanded.clone());
                Callback::from(move |group: LiveGroup| {
                    expanded.set(false);
                    on_open.emit(group);
                })
            };
            let side_channels = html! {
                <div class="tp__web-live__menu">
                    <div class="tp__web-live__group-picker">
                        <TextButton
                            name="fullscreen-group"
                            icon={if *groups_expanded { "ExpandLess" } else { "ExpandMore" }}
                            title={current_group}
                            aria_label={Some(translate.t("LABEL.WEB_PLAYER_GROUP"))}
                            aria_pressed={Some(groups_expanded.to_string())}
                            onclick={on_toggle_groups}
                        />
                        if *groups_expanded {
                            <div class="tp__web-live__groups">
                                <GroupMenu
                                    groups={loaded.clone()}
                                    total_count={total_live_count(&loaded)}
                                    favourites_count={live_favourites_count}
                                    open={list.group.clone()}
                                    on_open={on_open_group}
                                />
                            </div>
                        }
                    </div>
                    // Plain channels also while the guide is on: ChannelMenu reads the same items.
                    <ChannelMenu key={group_key.clone()} list={list.clone()} playing={playing_id}
                        on_select={on_select.clone()} />
                </div>
            };
            let programme_line = channel_guide
                .as_ref()
                .and_then(|guide| running_programme(&guide.programmes, chrono::Utc::now().timestamp()))
                .map(|programme| {
                    let range = programme_range(programme, &locale.code);
                    let programme_title = programme.title.trim();
                    if programme_title.is_empty() {
                        range
                    } else {
                        format!("{programme_title} ({range})")
                    }
                });
            let title = title.unwrap_or_else(|| {
                html! {
                    <>
                        <div class="tp__web-live__title-main">
                            <h2>{ &channel.name }</h2>
                            <FavouriteButton kind={PlayerFavouriteKind::Live} virtual_id={channel.virtual_id} />
                        </div>
                        <span>{ programme_line.unwrap_or_else(|| channel.group.clone()) }</span>
                    </>
                }
            });
            html! {
                <>
                    <ChannelPlayer virtual_id={channel.virtual_id} past={(*past).clone()}
                        channel_name={channel.name.clone()}
                        on_stopped={on_stopped.clone()} on_programmes={on_programmes.clone()}
                        on_channel_step={Some(on_channel_step.clone())} channels={Some(side_channels)} />
                    <div class="tp__web-live__title">{ title }</div>
                </>
            }
        }
        None => html! { <NoContent icon="Live" text={translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL")} /> },
    };
    let guide_open = list.guide.is_some();
    let on_tools = {
        let tools_open = tools_open.clone();
        Callback::from(move |open: bool| {
            set_local_storage_item(TOOLS_KEY, if open { "1" } else { "0" });
            tools_open.set(open);
        })
    };
    let tools_title = tools_title(
        &[translate.t("LABEL.SEARCH"), translate.t("LABEL.PLAYLIST_EPG")],
        (guide_open && *guide_day != 0).then_some(day_label.as_str()),
    );
    let channels = html! {
        <>
          <CollapsePanel class="tp__web-live__head" title={tools_title} expanded={*tools_open} on_state_change={on_tools}>
            <div class="tp__web-titles__toolbar tp__web-live__toolbar">
                <div class="tp__web-titles__search tp__web-live__search">
                    <Search min_length={1} regex={false} onsearch={Some(on_search.clone())} />
                </div>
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
            if *guide_shown && list.group != Some(LiveGroup::Favourites) {
                <div class="tp__web-live__tools">
                    <TextButton
                        name="previous-day"
                        icon="ChevronLeft"
                        title={translate.t("LABEL.WEB_PLAYER_PROGRAMME_PREVIOUS_DAY")}
                        disabled={*guide_day <= -max_back}
                        onclick={on_day_step.clone()}
                    />
                    <span class="tp__web-live__day">{ day_label }</span>
                    <TextButton
                        name="now"
                        icon="Clock"
                        title={translate.t("LABEL.WEB_PLAYER_NOW")}
                        onclick={on_now}
                    />
                    <TextButton
                        name="next-day"
                        icon="ChevronRight"
                        title={translate.t("LABEL.WEB_PLAYER_PROGRAMME_NEXT_DAY")}
                        disabled={*guide_day >= 0}
                        onclick={on_day_step}
                    />
                </div>
            }
          </CollapsePanel>
            // A new list starts at its top.
            if let Some(guide) = &list.guide {
                <GuidePane key={group_key} guide={guide.clone()} list={list.clone()} playing={playing_id} {on_select}
                    {on_archive} resize_tick={*resize_tick} now_tick={*now_tick} />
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
                <nav class="tp__web-live__group-nav" aria-label={translate.t("LABEL.GROUPS")}>
                    <GroupMenu
                        groups={loaded.clone()}
                        total_count={total_live_count(&loaded)}
                        favourites_count={live_favourites_count}
                        open={list.group.clone()}
                        {on_open}
                    />
                </nav>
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

#[cfg(test)]
mod tests {
    use super::{
        channel_for_key, line_delay_ms, select_outcome, tools_open_at_start, tools_title, update_known_back_days,
        LiveGroup, PlayerAction, SelectOutcome,
    };
    use shared::model::{UserLiveChannelDto, UserLiveGuideProgrammeDto};
    use std::rc::Rc;

    fn channel(virtual_id: u32) -> Rc<UserLiveChannelDto> {
        Rc::new(UserLiveChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
            catchup_days: None,
        })
    }

    fn programme(start_ts: i64, stop_ts: i64) -> UserLiveGuideProgrammeDto {
        UserLiveGuideProgrammeDto {
            start: String::new(),
            start_ts,
            stop: String::new(),
            stop_ts,
            title: "P".to_string(),
            description: String::new(),
        }
    }

    #[test]
    fn the_tools_start_folded_on_a_phone_until_the_user_chooses() {
        assert!(!tools_open_at_start(None, Some(780.0)));
        assert!(tools_open_at_start(None, Some(781.0)));
        assert!(tools_open_at_start(None, None));
        assert!(tools_open_at_start(Some("1"), Some(400.0)));
        assert!(!tools_open_at_start(Some("0"), Some(1920.0)));
    }

    #[test]
    fn the_folded_tools_name_a_day_other_than_today() {
        let names = ["Search".to_string(), "EPG".to_string()];
        assert_eq!(tools_title(&names, None), "Search, EPG");
        assert_eq!(tools_title(&names, Some("Friday")), "Search, EPG, Friday");
    }

    #[test]
    fn clicking_the_playing_channel_keeps_playback_and_guide() {
        assert_eq!(select_outcome(Some(7), 7), SelectOutcome::KeepPlaying);
        assert_eq!(select_outcome(Some(7), 8), SelectOutcome::Restart);
        assert_eq!(select_outcome(None, 7), SelectOutcome::Restart);
    }

    #[test]
    fn the_programme_line_timer_aims_at_the_end_of_the_running_programme() {
        let programmes = vec![programme(100, 200), programme(200, 300)];
        assert_eq!(line_delay_ms(&programmes, 150), 50_000, "aimed at 200");
        assert_eq!(line_delay_ms(&programmes, 199), 1_000, "aimed at 200, one second left");
        assert_eq!(line_delay_ms(&programmes, 50), 50_000, "aimed at the next start 100");
        assert_eq!(line_delay_ms(&programmes, 200), 60_000, "300 is a minute away, capped");
        assert_eq!(line_delay_ms(&programmes, 300), 60_000, "nothing runs, ask again in a minute");
        assert_eq!(line_delay_ms(&[], 150), 60_000);
        assert_eq!(line_delay_ms(&[programme(100_000, 200_000)], 0), 60_000, "far ends do not overflow");
    }

    #[test]
    fn page_keys_choose_the_first_or_last_channel_only_while_nothing_plays() {
        let items = vec![channel(10), channel(20), channel(30)];
        let id = |found: Option<Rc<UserLiveChannelDto>>| found.map(|channel| channel.virtual_id);
        assert_eq!(id(channel_for_key(&items, None, Some(PlayerAction::ChannelDown))), Some(10));
        assert_eq!(id(channel_for_key(&items, None, Some(PlayerAction::ChannelUp))), Some(30));
        assert_eq!(
            id(channel_for_key(&items, Some(10), Some(PlayerAction::ChannelDown))),
            None,
            "the stage owns the keys"
        );
        assert_eq!(id(channel_for_key(&items, None, Some(PlayerAction::TogglePlay))), None);
        assert_eq!(id(channel_for_key(&items, None, None)), None);
        assert_eq!(id(channel_for_key(&[], None, Some(PlayerAction::ChannelDown))), None);
    }

    fn named(name: &str) -> Option<LiveGroup> { Some(LiveGroup::Named(Rc::from(name))) }

    #[test]
    fn back_limit_keeps_the_largest_of_the_group_and_resets_on_change() {
        let (mut group_key, mut known) = (None::<LiveGroup>, None::<i64>);
        let group_a = named("a");
        let group_b = named("b");
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_a, [Some(7)], true), 7);
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_a, [Some(7), Some(10)], true), 10);
        // A day step reloads the first page only: the limit must not shrink.
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_a, [Some(3)], true), 10);
        // While that page loads the list is empty: keep the limit of the group.
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_a, [], false), 10);
        // A new group starts again, with the default until its channels are there.
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_b, [], false), 1);
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_b, [Some(0)], true), 0);
        assert_eq!(update_known_back_days(&mut group_key, &mut known, &group_a, [Some(2)], true), 2);
    }
}
