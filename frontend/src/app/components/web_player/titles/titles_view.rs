use super::{
    backdrop::BackdropStage,
    model::{
        choose_backdrop, format_rating, grid_move_index, search_query_from_request, total_group_count,
        BackdropFinishOutcome, BackdropImage, BackdropRequestState, BackdropSelectOutcome, CachedTitleDetails,
        CatalogPagingState, CatalogQueryKey, GridNavKey, PageFinishOutcome, PlayRequest, RequestGuard,
        CATALOG_PAGE_LIMIT, HOVER_BACKDROP_DELAY_MS,
    },
    title_details::TitleDetails,
};
use crate::{
    app::components::{AppIcon, LoadingIndicator, NoContent, Search, TextButton},
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{TitleKind, WebCatalogService},
};
use gloo_timers::callback::Timeout;
use shared::model::{CatalogGroupDto, CatalogTitleDto, SearchRequest};
use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{window, Element, HtmlElement};
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, Clone, PartialEq)]
pub struct TitlesViewProps {
    pub kind: TitleKind,
    pub on_play: Callback<PlayRequest>,
}

#[derive(Properties, Clone, PartialEq)]
struct PosterCardProps {
    item: CatalogTitleDto,
    is_current: bool,
    index: usize,
    on_open: Callback<CatalogTitleDto>,
    on_hover_start: Callback<CatalogTitleDto>,
    on_hover_end: Callback<()>,
    on_focus: Callback<CatalogTitleDto>,
    on_keydown: Callback<(usize, KeyboardEvent)>,
}

#[component]
fn PosterCard(props: &PosterCardProps) -> Html {
    let broken = use_state(|| false);
    {
        let broken = broken.clone();
        use_effect_with(props.item.poster.clone(), move |_| {
            broken.set(false);
            || ()
        });
    }

    let item = &props.item;
    let poster_url = item.poster.as_deref().map(str::trim).filter(|url| !url.is_empty());
    let rating = format_rating(item.rating);

    let onclick = {
        let on_open = props.on_open.clone();
        let item = item.clone();
        Callback::from(move |_: MouseEvent| on_open.emit(item.clone()))
    };
    let onmouseenter = {
        let on_hover_start = props.on_hover_start.clone();
        let item = item.clone();
        Callback::from(move |_: MouseEvent| on_hover_start.emit(item.clone()))
    };
    let onmouseleave = {
        let on_hover_end = props.on_hover_end.clone();
        Callback::from(move |_: MouseEvent| on_hover_end.emit(()))
    };
    let onfocus = {
        let on_focus = props.on_focus.clone();
        let item = item.clone();
        Callback::from(move |_: FocusEvent| on_focus.emit(item.clone()))
    };
    let onkeydown = {
        let on_keydown = props.on_keydown.clone();
        let index = props.index;
        Callback::from(move |event: KeyboardEvent| on_keydown.emit((index, event)))
    };
    let onerror = {
        let broken = broken.clone();
        Callback::from(move |_: Event| broken.set(true))
    };

    html! {
        <button
            type="button"
            class={classes!("tp__web-titles__card", props.is_current.then_some("tp__web-titles__card--current"))}
            data-virtual-id={item.virtual_id.to_string()}
            aria-label={item.title.clone()}
            {onclick}
            {onmouseenter}
            {onmouseleave}
            {onfocus}
            {onkeydown}
        >
            <div class="tp__web-titles__poster">
                if let Some(url) = poster_url.filter(|_| !*broken) {
                    <img src={url.to_string()} alt="" loading="lazy" decoding="async" {onerror} />
                } else {
                    <div class="tp__web-titles__poster-fallback" aria-hidden="true">
                        <span>{ &item.title }</span>
                    </div>
                }
            </div>
            <span class="tp__web-titles__card-caption" aria-hidden="true">
                <span class="tp__web-titles__card-title">{ &item.title }</span>
                if item.year.is_some() || rating.is_some() {
                    <span class="tp__web-titles__card-meta">
                        if let Some(year) = item.year {
                            <span>{ year }</span>
                        }
                        if let Some(score) = rating {
                            <span class="tp__web-titles__rating">
                                <AppIcon name="Star" />
                                <span>{ score }</span>
                            </span>
                        }
                    </span>
                }
            </span>
        </button>
    }
}

fn any_entry_intersecting(entries: &JsValue) -> bool {
    let Ok(array) = entries.clone().dyn_into::<js_sys::Array>() else {
        return false;
    };
    for index in 0..array.length() {
        let entry = array.get(index);
        if js_sys::Reflect::get(&entry, &JsValue::from("isIntersecting"))
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

#[derive(Properties, PartialEq)]
struct InfiniteScrollTriggerProps {
    on_reached: Callback<()>,
}

#[component]
fn InfiniteScrollTrigger(props: &InfiniteScrollTriggerProps) -> Html {
    let node_ref = use_node_ref();
    let callback_ref = use_mut_ref(|| props.on_reached.clone());

    {
        let callback_ref = callback_ref.clone();
        let next = props.on_reached.clone();
        use_effect_with(next, move |next| {
            *callback_ref.borrow_mut() = next.clone();
            || ()
        });
    }

    {
        let node_ref = node_ref.clone();
        let callback_ref = callback_ref.clone();
        use_effect_with((), move |()| {
            let Some(element) = node_ref.cast::<Element>() else {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            };
            let closure = Closure::wrap(Box::new(move |entries: JsValue, _: JsValue| {
                if any_entry_intersecting(&entries) {
                    callback_ref.borrow().emit(());
                }
            }) as Box<dyn FnMut(JsValue, JsValue)>);
            let cleanup: Box<dyn FnOnce()> = match web_sys::IntersectionObserver::new(closure.as_ref().unchecked_ref())
            {
                Ok(observer) => {
                    observer.observe(&element);
                    Box::new(move || {
                        observer.disconnect();
                        drop(closure);
                    })
                }
                Err(_) => Box::new(|| ()),
            };
            cleanup
        });
    }

    html! { <div ref={node_ref} class="tp__web-titles__sentinel" aria-hidden="true" /> }
}

fn measure_grid_columns(grid: &Element) -> usize {
    let children = grid.children();
    let len = children.length();
    if len <= 1 {
        return 1;
    }
    let Some(first) = children.item(0) else {
        return 1;
    };
    let first_top = first.get_bounding_client_rect().top();
    let mut cols = 0usize;
    for idx in 0..len {
        let Some(child) = children.item(idx) else {
            break;
        };
        if (child.get_bounding_client_rect().top() - first_top).abs() <= 2.0 {
            cols += 1;
        } else {
            break;
        }
    }
    cols.max(1)
}

fn fetch_next_page(
    service: Rc<WebCatalogService>,
    paging: Rc<RefCell<CatalogPagingState>>,
    paging_tick: UseStateHandle<u64>,
    on_first_page: Callback<Option<CatalogTitleDto>>,
) {
    let Some((req_gen, query, offset)) = paging.borrow_mut().begin_next_page() else {
        return;
    };
    paging_tick.set((*paging_tick).wrapping_add(1));

    spawn_local(async move {
        let result = service
            .get_titles_page(query.kind, query.group.as_deref(), query.search.as_deref(), offset, CATALOG_PAGE_LIMIT)
            .await
            .ok()
            .flatten();
        let outcome = paging.borrow_mut().finish_page(req_gen, &query, offset, result);
        let first_item = paging.borrow().items.first().cloned();
        paging_tick.set((*paging_tick).wrapping_add(1));
        match outcome {
            PageFinishOutcome::Applied if offset == 0 => {
                on_first_page.emit(first_item);
            }
            PageFinishOutcome::DroppedStartPending => {
                fetch_next_page(service, paging, paging_tick, on_first_page);
            }
            PageFinishOutcome::Applied | PageFinishOutcome::Failed | PageFinishOutcome::Dropped => {}
        }
    });
}

fn start_backdrop_fetch(
    service: Rc<WebCatalogService>,
    backdrop_state: Rc<RefCell<BackdropRequestState>>,
    active_backdrop: UseStateHandle<Option<BackdropImage>>,
    current_genre: UseStateHandle<Option<String>>,
    seq: u64,
    kind: TitleKind,
    virtual_id: u32,
) {
    spawn_local(async move {
        let details = match kind {
            TitleKind::Movies => service
                .get_movie_details(virtual_id, false)
                .await
                .ok()
                .flatten()
                .map(|dto| CachedTitleDetails::from_dto(&dto, None)),
            TitleKind::Series => service
                .get_series_details(virtual_id, false)
                .await
                .ok()
                .flatten()
                .map(|dto| CachedTitleDetails::from_dto(&dto.details, None)),
        };

        let finish = backdrop_state.borrow_mut().finish(seq, kind, virtual_id, details);
        match finish {
            BackdropFinishOutcome::Applied(resolved) => {
                active_backdrop.set(resolved.backdrop);
                current_genre.set(resolved.genre);
            }
            BackdropFinishOutcome::DroppedStartNext { seq: next_seq, kind: next_kind, virtual_id: next_id } => {
                start_backdrop_fetch(
                    service,
                    backdrop_state,
                    active_backdrop,
                    current_genre,
                    next_seq,
                    next_kind,
                    next_id,
                );
            }
            BackdropFinishOutcome::Dropped => {}
        }
    });
}

fn select_backdrop_title(
    service: &Rc<WebCatalogService>,
    backdrop_state: &Rc<RefCell<BackdropRequestState>>,
    active_backdrop: &UseStateHandle<Option<BackdropImage>>,
    current_genre: &UseStateHandle<Option<String>>,
    kind: TitleKind,
    title: &CatalogTitleDto,
) {
    match backdrop_state.borrow_mut().select(kind, title.virtual_id, title.poster.clone()) {
        BackdropSelectOutcome::Cached(details) => {
            active_backdrop.set(details.backdrop);
            current_genre.set(details.genre);
        }
        BackdropSelectOutcome::Fetch { seq, kind, virtual_id } => {
            start_backdrop_fetch(
                Rc::clone(service),
                Rc::clone(backdrop_state),
                active_backdrop.clone(),
                current_genre.clone(),
                seq,
                kind,
                virtual_id,
            );
        }
        BackdropSelectOutcome::Queued => {}
    }
}

fn render_groups_rail(
    translate: &YewI18n,
    groups: &[CatalogGroupDto],
    selected_group: &Option<String>,
    on_select: &Callback<String>,
) -> Html {
    let total = total_group_count(groups);
    let all_active = selected_group.is_none();
    html! {
        <nav class="tp__web-titles__groups" aria-label={translate.t("LABEL.GROUPS")}>
            <TextButton
                class={if all_active { "tp__web-titles__group-btn active" } else { "tp__web-titles__group-btn" }}
                name=""
                title={translate.t("LABEL.ALL")}
                badge={Some(total.to_string())}
                aria_pressed={Some(all_active.to_string())}
                onclick={on_select.clone()}
            />
            { for groups.iter().map(|group| {
                let is_active = selected_group.as_deref() == Some(group.group.as_str());
                html! {
                    <TextButton
                        key={group.group.clone()}
                        class={if is_active { "tp__web-titles__group-btn active" } else { "tp__web-titles__group-btn" }}
                        name={group.group.clone()}
                        title={group.group.clone()}
                        badge={Some(group.count.to_string())}
                        aria_pressed={Some(is_active.to_string())}
                        onclick={on_select.clone()}
                    />
                }
            }) }
        </nav>
    }
}

fn render_facts_header(
    translate: &YewI18n,
    kind: TitleKind,
    current_title: Option<&CatalogTitleDto>,
    current_genre: Option<&str>,
) -> Html {
    let fallback_heading = match kind {
        TitleKind::Movies => translate.t("LABEL.WEB_PLAYER_MOVIES"),
        TitleKind::Series => translate.t("LABEL.WEB_PLAYER_SERIES"),
    };
    let Some(title) = current_title else {
        return html! {
            <header class="tp__web-titles__facts">
                <h1 class="tp__web-titles__facts-title">{ fallback_heading }</h1>
            </header>
        };
    };
    let rating = format_rating(title.rating);
    let genre = current_genre.map(str::trim).filter(|g| !g.is_empty());

    html! {
        <header class="tp__web-titles__facts">
            <h1 class="tp__web-titles__facts-title">{ &title.title }</h1>
            if title.year.is_some() || rating.is_some() || genre.is_some() {
                <div class="tp__web-titles__facts-meta">
                    if let Some(year) = title.year {
                        <span>{ year }</span>
                    }
                    if let Some(score) = rating {
                        <span class="tp__web-titles__rating">
                            <AppIcon name="Star" />
                            <span>{ score }</span>
                        </span>
                    }
                    if let Some(genre_text) = genre {
                        <span>{ genre_text }</span>
                    }
                </div>
            }
        </header>
    }
}

#[derive(Properties, Clone, PartialEq)]
struct TitlesGridProps {
    kind: TitleKind,
    items: Vec<CatalogTitleDto>,
    current_id: Option<u32>,
    is_loading_initial: bool,
    is_loading_more: bool,
    can_load_more: bool,
    has_error: bool,
    grid_ref: NodeRef,
    on_open: Callback<CatalogTitleDto>,
    on_hover_start: Callback<CatalogTitleDto>,
    on_hover_end: Callback<()>,
    on_focus: Callback<CatalogTitleDto>,
    on_keydown: Callback<(usize, KeyboardEvent)>,
    on_load_more: Callback<()>,
    on_retry: Callback<()>,
}

#[component]
fn TitlesGrid(props: &TitlesGridProps) -> Html {
    let translate = use_translation();
    let on_retry_btn = {
        let on_retry = props.on_retry.clone();
        Callback::from(move |_: String| on_retry.emit(()))
    };

    if props.is_loading_initial {
        return html! {
            <div class="tp__web-titles__status">
                <LoadingIndicator loading={true} />
            </div>
        };
    }
    if props.items.is_empty() && props.has_error {
        return html! {
            <div class="tp__web-titles__status">
                <NoContent
                    icon="Error"
                    text={translate.t("LABEL.WEB_PLAYER_LOAD_FAILED")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={props.on_retry.clone()}
                />
            </div>
        };
    }
    if props.items.is_empty() {
        return html! {
            <div class="tp__web-titles__status">
                <NoContent
                    icon={if props.kind == TitleKind::Movies { "Movie" } else { "Series" }}
                    text={translate.t("LABEL.WEB_PLAYER_NO_TITLES")}
                />
            </div>
        };
    }

    let aria_label = if props.kind == TitleKind::Movies {
        translate.t("LABEL.WEB_PLAYER_MOVIES")
    } else {
        translate.t("LABEL.WEB_PLAYER_SERIES")
    };

    html! {
        <>
            <div class="tp__web-titles__grid" ref={props.grid_ref.clone()} role="region" {aria_label}>
                { for props.items.iter().enumerate().map(|(index, item)| html! {
                    <PosterCard
                        key={item.virtual_id}
                        item={item.clone()}
                        is_current={props.current_id == Some(item.virtual_id)}
                        {index}
                        on_open={props.on_open.clone()}
                        on_hover_start={props.on_hover_start.clone()}
                        on_hover_end={props.on_hover_end.clone()}
                        on_focus={props.on_focus.clone()}
                        on_keydown={props.on_keydown.clone()}
                    />
                }) }
            </div>
            if props.is_loading_more {
                <div class="tp__web-titles__more">
                    <LoadingIndicator loading={true} />
                </div>
            }
            if props.has_error {
                <div class="tp__web-titles__more">
                    <span class="tp__error-text">{ translate.t("LABEL.WEB_PLAYER_LOAD_FAILED") }</span>
                    <TextButton
                        name="retry-page"
                        icon="Refresh"
                        title={translate.t("LABEL.RETRY")}
                        onclick={on_retry_btn}
                    />
                </div>
            }
            if props.can_load_more {
                <InfiniteScrollTrigger on_reached={props.on_load_more.clone()} />
            }
        </>
    }
}

#[derive(Clone)]
struct ScrollFocusRestore {
    detail_open: bool,
    grid_scroll_ref: NodeRef,
    grid_ref: NodeRef,
    saved_scroll_top: Rc<RefCell<i32>>,
    saved_window_scroll_y: Rc<RefCell<f64>>,
    saved_focus_id: Rc<RefCell<Option<u32>>>,
}

#[hook]
fn use_restore_grid_scroll_and_focus(restore: ScrollFocusRestore) {
    let was_detail_open = use_mut_ref(|| false);
    use_effect_with(restore.detail_open, move |is_open| {
        let was_open = *was_detail_open.borrow();
        *was_detail_open.borrow_mut() = *is_open;
        if was_open && !*is_open {
            let scroll_top = *restore.saved_scroll_top.borrow();
            let window_y = *restore.saved_window_scroll_y.borrow();
            let focus_id = *restore.saved_focus_id.borrow();
            if let (Some(id), Some(grid)) = (focus_id, restore.grid_ref.cast::<Element>()) {
                let selector = format!("[data-virtual-id=\"{id}\"]");
                if let Ok(Some(card)) = grid.query_selector(&selector) {
                    if let Ok(html_card) = card.dyn_into::<HtmlElement>() {
                        let _ = html_card.focus();
                    }
                }
            }
            if let Some(scroller) = restore.grid_scroll_ref.cast::<HtmlElement>() {
                scroller.set_scroll_top(scroll_top);
            }
            if window_y > 0.0 {
                if let Some(win) = window() {
                    win.scroll_to_with_x_and_y(0.0, window_y);
                }
            }
        }
        || ()
    });
}

#[hook]
fn use_groups_loader(
    service: Rc<WebCatalogService>,
    kind: TitleKind,
    selected_group: UseStateHandle<Option<String>>,
    search_query: UseStateHandle<Option<String>>,
    selected_detail: UseStateHandle<Option<CatalogTitleDto>>,
    hover_timer: Rc<RefCell<Option<Timeout>>>,
) -> UseStateHandle<Vec<CatalogGroupDto>> {
    let groups = use_state(Vec::<CatalogGroupDto>::new);
    let groups_guard = use_mut_ref(RequestGuard::new);
    let groups_handle = groups.clone();
    use_effect_with(kind, move |kind| {
        let kind = *kind;
        let gen = groups_guard.borrow_mut().begin();
        *hover_timer.borrow_mut() = None;
        selected_group.set(None);
        search_query.set(None);
        selected_detail.set(None);
        groups_handle.set(Vec::new());
        spawn_local(async move {
            let loaded = service.get_groups(kind).await.ok().flatten().unwrap_or_default();
            if groups_guard.borrow().is_current(gen) {
                groups_handle.set(loaded);
            }
        });
        || ()
    });
    groups
}

#[derive(Clone)]
struct TitlesHandles {
    catalog_service: Rc<WebCatalogService>,
    kind: TitleKind,
    is_rtl: bool,
    selected_group: UseStateHandle<Option<String>>,
    search_query: UseStateHandle<Option<String>>,
    paging: Rc<RefCell<CatalogPagingState>>,
    paging_tick: UseStateHandle<u64>,
    backdrop_state: Rc<RefCell<BackdropRequestState>>,
    current_title: UseStateHandle<Option<CatalogTitleDto>>,
    active_backdrop: UseStateHandle<Option<BackdropImage>>,
    current_genre: UseStateHandle<Option<String>>,
    hover_timer: Rc<RefCell<Option<Timeout>>>,
    selected_detail: UseStateHandle<Option<CatalogTitleDto>>,
    grid_scroll_ref: NodeRef,
    grid_ref: NodeRef,
    saved_scroll_top: Rc<RefCell<i32>>,
    saved_window_scroll_y: Rc<RefCell<f64>>,
    saved_focus_id: Rc<RefCell<Option<u32>>>,
}

#[derive(Clone)]
struct TitlesCallbacks {
    on_first_page: Callback<Option<CatalogTitleDto>>,
    select_group: Callback<String>,
    search: Callback<SearchRequest>,
    load_more: Callback<()>,
    retry: Callback<()>,
    hover_start: Callback<CatalogTitleDto>,
    hover_end: Callback<()>,
    focus: Callback<CatalogTitleDto>,
    open_title: Callback<CatalogTitleDto>,
    card_keydown: Callback<(usize, KeyboardEvent)>,
    detail_back: Callback<()>,
    detail_backdrop: Callback<Option<BackdropImage>>,
    detail_cache: Callback<(TitleKind, u32, CachedTitleDetails)>,
}

fn build_first_page_callback(h: &TitlesHandles) -> Callback<Option<CatalogTitleDto>> {
    let catalog_service = Rc::clone(&h.catalog_service);
    let backdrop_state = h.backdrop_state.clone();
    let current_title = h.current_title.clone();
    let active_backdrop = h.active_backdrop.clone();
    let current_genre = h.current_genre.clone();
    let hover_timer = h.hover_timer.clone();
    let kind = h.kind;
    Callback::from(move |first: Option<CatalogTitleDto>| {
        *hover_timer.borrow_mut() = None;
        current_title.set(first.clone());
        if let Some(title) = first {
            select_backdrop_title(&catalog_service, &backdrop_state, &active_backdrop, &current_genre, kind, &title);
        } else {
            active_backdrop.set(None);
            current_genre.set(None);
        }
    })
}

fn build_hover_and_focus_callbacks(
    h: &TitlesHandles,
) -> (Callback<CatalogTitleDto>, Callback<()>, Callback<CatalogTitleDto>) {
    let hover_start = {
        let catalog_service = Rc::clone(&h.catalog_service);
        let backdrop_state = h.backdrop_state.clone();
        let current_title = h.current_title.clone();
        let active_backdrop = h.active_backdrop.clone();
        let current_genre = h.current_genre.clone();
        let hover_timer = h.hover_timer.clone();
        let kind = h.kind;
        Callback::from(move |item: CatalogTitleDto| {
            *hover_timer.borrow_mut() = None;
            let genre = backdrop_state.borrow_mut().peek_genre(kind, item.virtual_id);
            current_title.set(Some(item.clone()));
            current_genre.set(genre);
            let catalog_service = Rc::clone(&catalog_service);
            let backdrop_state = backdrop_state.clone();
            let active_backdrop = active_backdrop.clone();
            let current_genre = current_genre.clone();
            let timer = Timeout::new(HOVER_BACKDROP_DELAY_MS, move || {
                select_backdrop_title(&catalog_service, &backdrop_state, &active_backdrop, &current_genre, kind, &item);
            });
            *hover_timer.borrow_mut() = Some(timer);
        })
    };
    let hover_end = {
        let hover_timer = h.hover_timer.clone();
        Callback::from(move |()| *hover_timer.borrow_mut() = None)
    };
    let focus = {
        let catalog_service = Rc::clone(&h.catalog_service);
        let backdrop_state = h.backdrop_state.clone();
        let current_title = h.current_title.clone();
        let active_backdrop = h.active_backdrop.clone();
        let current_genre = h.current_genre.clone();
        let hover_timer = h.hover_timer.clone();
        let kind = h.kind;
        Callback::from(move |item: CatalogTitleDto| {
            *hover_timer.borrow_mut() = None;
            let genre = backdrop_state.borrow_mut().peek_genre(kind, item.virtual_id);
            current_title.set(Some(item.clone()));
            current_genre.set(genre);
            select_backdrop_title(&catalog_service, &backdrop_state, &active_backdrop, &current_genre, kind, &item);
        })
    };
    (hover_start, hover_end, focus)
}

fn build_navigation_callbacks(h: &TitlesHandles) -> (Callback<CatalogTitleDto>, Callback<(usize, KeyboardEvent)>) {
    let open_title = {
        let hover_timer = h.hover_timer.clone();
        let selected_detail = h.selected_detail.clone();
        let grid_scroll_ref = h.grid_scroll_ref.clone();
        let saved_scroll_top = h.saved_scroll_top.clone();
        let saved_window_scroll_y = h.saved_window_scroll_y.clone();
        let saved_focus_id = h.saved_focus_id.clone();
        Callback::from(move |item: CatalogTitleDto| {
            *hover_timer.borrow_mut() = None;
            *saved_scroll_top.borrow_mut() = grid_scroll_ref.cast::<HtmlElement>().map_or(0, |el| el.scroll_top());
            *saved_window_scroll_y.borrow_mut() = window().and_then(|win| win.scroll_y().ok()).unwrap_or(0.0);
            *saved_focus_id.borrow_mut() = Some(item.virtual_id);
            selected_detail.set(Some(item));
        })
    };
    let card_keydown = {
        let grid_ref = h.grid_ref.clone();
        let paging = h.paging.clone();
        let is_rtl = h.is_rtl;
        Callback::from(move |(index, event): (usize, KeyboardEvent)| {
            let Some(nav_key) = GridNavKey::from_key(&event.key()) else {
                return;
            };
            let Some(grid) = grid_ref.cast::<Element>() else {
                return;
            };
            let count = paging.borrow().items.len();
            let cols = measure_grid_columns(&grid);
            if let Some(next_idx) = grid_move_index(index, count, cols, nav_key, is_rtl) {
                event.prevent_default();
                if let Some(next_card) = u32::try_from(next_idx)
                    .ok()
                    .and_then(|idx| grid.children().item(idx))
                    .and_then(|el| el.dyn_into::<HtmlElement>().ok())
                {
                    let _ = next_card.focus();
                }
            }
        })
    };
    (open_title, card_keydown)
}

fn build_titles_callbacks(h: &TitlesHandles) -> TitlesCallbacks {
    let on_first_page = build_first_page_callback(h);
    let (hover_start, hover_end, focus) = build_hover_and_focus_callbacks(h);
    let (open_title, card_keydown) = build_navigation_callbacks(h);
    let select_group = {
        let selected_group = h.selected_group.clone();
        Callback::from(move |name: String| {
            let next = if name.is_empty() { None } else { Some(name) };
            if *selected_group != next {
                selected_group.set(next);
            }
        })
    };
    let search = {
        let search_query = h.search_query.clone();
        Callback::from(move |request: SearchRequest| {
            let next = search_query_from_request(&request);
            if *search_query != next {
                search_query.set(next);
            }
        })
    };
    let load_more = {
        let service = Rc::clone(&h.catalog_service);
        let paging = h.paging.clone();
        let paging_tick = h.paging_tick.clone();
        let first = on_first_page.clone();
        Callback::from(move |()| {
            fetch_next_page(Rc::clone(&service), paging.clone(), paging_tick.clone(), first.clone());
        })
    };
    let retry = {
        let service = Rc::clone(&h.catalog_service);
        let paging = h.paging.clone();
        let paging_tick = h.paging_tick.clone();
        let first = on_first_page.clone();
        Callback::from(move |()| {
            if paging.borrow_mut().retry() {
                fetch_next_page(Rc::clone(&service), paging.clone(), paging_tick.clone(), first.clone());
            }
        })
    };
    let detail_back = {
        let selected_detail = h.selected_detail.clone();
        Callback::from(move |()| selected_detail.set(None))
    };
    let detail_backdrop = {
        let active_backdrop = h.active_backdrop.clone();
        Callback::from(move |image: Option<BackdropImage>| active_backdrop.set(image))
    };
    let detail_cache = {
        let backdrop_state = h.backdrop_state.clone();
        let current_genre = h.current_genre.clone();
        Callback::from(move |(kind, virtual_id, details): (TitleKind, u32, CachedTitleDetails)| {
            current_genre.set(details.genre.clone());
            backdrop_state.borrow_mut().cache_details(kind, virtual_id, details);
        })
    };
    TitlesCallbacks {
        on_first_page,
        select_group,
        search,
        load_more,
        retry,
        hover_start,
        hover_end,
        focus,
        open_title,
        card_keydown,
        detail_back,
        detail_backdrop,
        detail_cache,
    }
}

#[hook]
fn use_paging_loader(h: &TitlesHandles, on_first_page: Callback<Option<CatalogTitleDto>>) {
    let catalog_service = Rc::clone(&h.catalog_service);
    let paging = h.paging.clone();
    let paging_tick = h.paging_tick.clone();
    let grid_scroll_ref = h.grid_scroll_ref.clone();
    let current_title = h.current_title.clone();
    let active_backdrop = h.active_backdrop.clone();
    let current_genre = h.current_genre.clone();
    let hover_timer = h.hover_timer.clone();
    use_effect_with((h.kind, (*h.selected_group).clone(), (*h.search_query).clone()), move |(kind, group, search)| {
        let query = CatalogQueryKey::new(*kind, group.clone(), search.clone());
        let changed = paging.borrow_mut().reset_query(query);
        let should_load = changed || (paging.borrow().items.is_empty() && paging.borrow().next_offset == Some(0));
        if changed {
            *hover_timer.borrow_mut() = None;
            current_title.set(None);
            active_backdrop.set(None);
            current_genre.set(None);
            if let Some(scroller) = grid_scroll_ref.cast::<HtmlElement>() {
                scroller.set_scroll_top(0);
            }
        }
        if should_load {
            fetch_next_page(Rc::clone(&catalog_service), paging.clone(), paging_tick.clone(), on_first_page);
        }
        || ()
    });
}

/// Movie and series browse page with backdrop preview, group sidebar, search, and paged poster grid.
#[component]
pub fn TitlesView(props: &TitlesViewProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let catalog_service = use_memo((), |()| Rc::new(WebCatalogService::new()));
    let selected_group = use_state(|| None::<String>);
    let search_query = use_state(|| None::<String>);
    let paging = use_mut_ref(|| CatalogPagingState::new(props.kind));
    let paging_tick = use_state(|| 0u64);
    let backdrop_state = use_mut_ref(BackdropRequestState::new);
    let current_title = use_state(|| None::<CatalogTitleDto>);
    let active_backdrop = use_state(|| None::<BackdropImage>);
    let current_genre = use_state(|| None::<String>);
    let hover_timer = use_mut_ref(|| None::<Timeout>);
    let selected_detail = use_state(|| None::<CatalogTitleDto>);
    let grid_scroll_ref = use_node_ref();
    let grid_ref = use_node_ref();
    let saved_scroll_top = use_mut_ref(|| 0i32);
    let saved_window_scroll_y = use_mut_ref(|| 0.0f64);
    let saved_focus_id = use_mut_ref(|| None::<u32>);

    let handles = TitlesHandles {
        catalog_service: Rc::clone(&catalog_service),
        kind: props.kind,
        is_rtl: locale.dir == "rtl",
        selected_group: selected_group.clone(),
        search_query,
        paging: paging.clone(),
        paging_tick: paging_tick.clone(),
        backdrop_state,
        current_title: current_title.clone(),
        active_backdrop: active_backdrop.clone(),
        current_genre: current_genre.clone(),
        hover_timer: hover_timer.clone(),
        selected_detail: selected_detail.clone(),
        grid_scroll_ref: grid_scroll_ref.clone(),
        grid_ref: grid_ref.clone(),
        saved_scroll_top: saved_scroll_top.clone(),
        saved_window_scroll_y: saved_window_scroll_y.clone(),
        saved_focus_id: saved_focus_id.clone(),
    };
    let groups = use_groups_loader(
        Rc::clone(&catalog_service),
        props.kind,
        handles.selected_group.clone(),
        handles.search_query.clone(),
        selected_detail.clone(),
        hover_timer,
    );
    let cb = build_titles_callbacks(&handles);
    use_paging_loader(&handles, cb.on_first_page.clone());
    use_restore_grid_scroll_and_focus(ScrollFocusRestore {
        detail_open: selected_detail.is_some(),
        grid_scroll_ref: grid_scroll_ref.clone(),
        grid_ref: grid_ref.clone(),
        saved_scroll_top,
        saved_window_scroll_y,
        saved_focus_id,
    });

    let _tick = *paging_tick;
    let snap = paging.borrow();
    let (is_loading_initial, is_loading_more, can_load_more, has_error, items) =
        (snap.is_loading_initial(), snap.is_loading_more(), snap.can_load_more(), snap.error, snap.items.clone());
    drop(snap);

    let active_group_heading = (*selected_group).clone().unwrap_or_else(|| translate.t("LABEL.ALL"));
    let current_id = (*current_title).as_ref().map(|item| item.virtual_id);
    let fallback_poster =
        (*selected_detail).as_ref().or((*current_title).as_ref()).and_then(|title| title.poster.clone());
    let detail_mode = selected_detail.is_some();
    let backdrop_for_stage = (*active_backdrop)
        .clone()
        .or_else(|| (*current_title).as_ref().and_then(|title| choose_backdrop(&[], title.poster.as_deref())));

    html! {
        <div class="tp__web-titles">
            <BackdropStage image={backdrop_for_stage} {fallback_poster} {detail_mode} />
            <div class="tp__web-titles__foreground">
                if let Some(detail_title) = (*selected_detail).clone() {
                    <TitleDetails
                        kind={props.kind}
                        virtual_id={detail_title.virtual_id}
                        initial_title={Some(detail_title)}
                        on_back={cb.detail_back}
                        on_play={props.on_play.clone()}
                        on_backdrop={Some(cb.detail_backdrop)}
                        on_cache_details={Some(cb.detail_cache)}
                    />
                } else {
                    <div class="tp__web-titles__layout">
                        { render_groups_rail(&translate, &groups, &selected_group, &cb.select_group) }
                        <div class="tp__web-titles__main">
                            { render_facts_header(&translate, props.kind, (*current_title).as_ref(), (*current_genre).as_deref()) }
                            <div class="tp__web-titles__toolbar">
                                <h2 class="tp__web-titles__group-heading">{ active_group_heading }</h2>
                                <div class="tp__web-titles__search">
                                    <Search
                                        key={format!("search-{:?}", props.kind)}
                                        min_length={1}
                                        onsearch={Some(cb.search)}
                                    />
                                </div>
                            </div>
                            <div class="tp__web-titles__grid-scroll" ref={grid_scroll_ref}>
                                <TitlesGrid
                                    kind={props.kind}
                                    {items}
                                    {current_id}
                                    {is_loading_initial}
                                    {is_loading_more}
                                    {can_load_more}
                                    {has_error}
                                    grid_ref={grid_ref}
                                    on_open={cb.open_title}
                                    on_hover_start={cb.hover_start}
                                    on_hover_end={cb.hover_end}
                                    on_focus={cb.focus}
                                    on_keydown={cb.card_keydown}
                                    on_load_more={cb.load_more}
                                    on_retry={cb.retry}
                                />
                            </div>
                        </div>
                    </div>
                }
            </div>
        </div>
    }
}
