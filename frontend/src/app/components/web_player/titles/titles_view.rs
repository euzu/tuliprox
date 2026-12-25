use super::{
    model::{
        format_rating, grid_move_index, total_group_count, BackdropImage, CachedTitleDetails, CatalogPagingState,
        CatalogQueryKey, GridNavKey, PageFinishOutcome, PlayRequest, RequestGuard, SearchField, TitleSearch, TitleSort,
        CATALOG_PAGE_LIMIT,
    },
    preview::{TitlePreviewEvent, TitlePreviewHandle, TitlePreviewStage},
    title_details::TitleDetails,
};
use crate::{
    app::components::{
        menu_item::MenuItem, select::Select, AppIcon, DropDownOption, DropDownSelection, LoadingIndicator, NoContent,
        Search, TextButton,
    },
    i18n::{use_active_locale, use_translation},
    services::{CatalogPageFilter, TitleKind, WebCatalogService},
    utils::{get_local_storage_item, set_local_storage_item},
};
use shared::model::{CatalogGroupDto, CatalogTitleDto, SearchRequest};
use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{window, Element, HtmlElement};
use yew::{platform::spawn_local, prelude::*};

/// The order the user chose last, kept in the browser.
const SORT_KEY: &str = "tuliprox.web_player.titles_sort";

#[derive(Properties, Clone, PartialEq)]
pub struct TitlesViewProps {
    pub kind: TitleKind,
    pub on_play: Callback<PlayRequest>,
    /// Title whose details open first, by virtual id alone. The details load it without a list entry.
    #[prop_or_default]
    pub open_virtual_id: Option<u32>,
    #[prop_or_default]
    pub progress_refresh_tick: u64,
    /// A playing title lies over this page.
    #[prop_or_default]
    pub covered: bool,
}

/// Placeholder list entry carrying only the id, until the details answer.
fn stub_title(virtual_id: u32) -> Rc<CatalogTitleDto> {
    Rc::new(CatalogTitleDto {
        virtual_id,
        title: String::new(),
        group: String::new(),
        poster: None,
        rating: None,
        year: None,
        added: None,
    })
}

#[derive(Properties, Clone)]
struct PosterCardProps {
    item: Rc<CatalogTitleDto>,
    index: usize,
    on_open: Callback<Rc<CatalogTitleDto>>,
    on_hover_start: Callback<Rc<CatalogTitleDto>>,
    on_hover_end: Callback<()>,
    on_focus: Callback<Rc<CatalogTitleDto>>,
    on_keydown: Callback<(usize, KeyboardEvent)>,
}

impl PartialEq for PosterCardProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.item, &other.item)
            && self.index == other.index
            && self.on_open == other.on_open
            && self.on_hover_start == other.on_hover_start
            && self.on_hover_end == other.on_hover_end
            && self.on_focus == other.on_focus
            && self.on_keydown == other.on_keydown
    }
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
        let item = Rc::clone(item);
        Callback::from(move |_: MouseEvent| on_open.emit(Rc::clone(&item)))
    };
    let onmouseenter = {
        let on_hover_start = props.on_hover_start.clone();
        let item = Rc::clone(item);
        Callback::from(move |_: MouseEvent| on_hover_start.emit(Rc::clone(&item)))
    };
    let onmouseleave = {
        let on_hover_end = props.on_hover_end.clone();
        Callback::from(move |_: MouseEvent| on_hover_end.emit(()))
    };
    let onfocus = {
        let on_focus = props.on_focus.clone();
        let item = Rc::clone(item);
        Callback::from(move |_: FocusEvent| on_focus.emit(Rc::clone(&item)))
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
            class="tp__web-titles__card"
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
                        <AppIcon name="Movie" />
                    </div>
                }
            </div>
            <span class="tp__web-titles__card-caption" aria-hidden="true">
                <span class="tp__web-titles__card-title" title={item.title.clone()}>{ &item.title }</span>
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

fn page_filter(query: &CatalogQueryKey) -> CatalogPageFilter<'_> {
    let search = query.search.as_ref();
    CatalogPageFilter {
        group: query.group.as_deref(),
        search: search.map(|search| search.text.as_str()),
        field: search.map_or("", |search| search.field.id()),
        regex: search.is_some_and(|search| search.regex),
        sort: query.sort.request(),
    }
}

fn fetch_next_page(
    service: Rc<WebCatalogService>,
    paging: Rc<RefCell<CatalogPagingState>>,
    paging_tick: UseStateHandle<u64>,
    on_first_page: Callback<Option<Rc<CatalogTitleDto>>>,
) {
    let Some((req_gen, query, offset)) = paging.borrow_mut().begin_next_page() else {
        return;
    };
    paging_tick.set((*paging_tick).wrapping_add(1));

    spawn_local(async move {
        let result =
            service.get_titles_page(query.kind, page_filter(&query), offset, CATALOG_PAGE_LIMIT).await.ok().flatten();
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

#[derive(Properties, Clone)]
struct GroupsRailProps {
    groups: Rc<Vec<CatalogGroupDto>>,
    selected_group: Option<String>,
    on_select: Callback<String>,
}

impl PartialEq for GroupsRailProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.groups, &other.groups)
            && self.selected_group == other.selected_group
            && self.on_select == other.on_select
    }
}

#[component]
fn GroupsRail(props: &GroupsRailProps) -> Html {
    let translate = use_translation();
    let total = total_group_count(&props.groups);
    let all_active = props.selected_group.is_none();
    let onclick = props.on_select.reform(|(name, _): (String, MouseEvent)| name);
    let entry = |name: String, label: String, count: usize, active: bool| {
        html! {
            <MenuItem
                key={name.clone()}
                name={name.clone()}
                {label}
                class={if active { "active" } else { "" }}
                trailing={html! { <span class="tp__web-live__count">{ count }</span> }}
                onclick={onclick.clone()}
            />
        }
    };
    html! {
        <nav class="tp__web-titles__groups tp__web-live__menu" aria-label={translate.t("LABEL.GROUPS")}>
            { entry(String::new(), translate.t("LABEL.ALL"), total, all_active) }
            { for props.groups.iter().map(|group| {
                let active = props.selected_group.as_deref() == Some(group.group.as_str());
                entry(group.group.clone(), group.group.clone(), group.count, active)
            }) }
        </nav>
    }
}

#[derive(Properties, Clone)]
struct TitlesGridProps {
    kind: TitleKind,
    items: Rc<Vec<Rc<CatalogTitleDto>>>,
    is_loading_initial: bool,
    is_loading_more: bool,
    can_load_more: bool,
    has_error: bool,
    grid_ref: NodeRef,
    on_open: Callback<Rc<CatalogTitleDto>>,
    on_hover_start: Callback<Rc<CatalogTitleDto>>,
    on_hover_end: Callback<()>,
    on_focus: Callback<Rc<CatalogTitleDto>>,
    on_keydown: Callback<(usize, KeyboardEvent)>,
    on_load_more: Callback<()>,
    on_retry: Callback<()>,
}

impl PartialEq for TitlesGridProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.items, &other.items)
            && self.kind == other.kind
            && self.is_loading_initial == other.is_loading_initial
            && self.is_loading_more == other.is_loading_more
            && self.can_load_more == other.can_load_more
            && self.has_error == other.has_error
            && self.grid_ref == other.grid_ref
            && self.on_open == other.on_open
            && self.on_hover_start == other.on_hover_start
            && self.on_hover_end == other.on_hover_end
            && self.on_focus == other.on_focus
            && self.on_keydown == other.on_keydown
            && self.on_load_more == other.on_load_more
            && self.on_retry == other.on_retry
    }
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
                        item={Rc::clone(item)}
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

#[derive(Properties, Clone)]
struct TitlesMainBodyProps {
    kind: TitleKind,
    active_group_heading: String,
    items: Rc<Vec<Rc<CatalogTitleDto>>>,
    is_loading_initial: bool,
    is_loading_more: bool,
    can_load_more: bool,
    has_error: bool,
    grid_scroll_ref: NodeRef,
    grid_ref: NodeRef,
    /// Text the list is filtered by when the page comes back from the details.
    search_query: Option<TitleSearch>,
    on_search: Callback<SearchRequest>,
    sort: TitleSort,
    on_sort: Callback<(String, DropDownSelection)>,
    on_open: Callback<Rc<CatalogTitleDto>>,
    on_hover_start: Callback<Rc<CatalogTitleDto>>,
    on_hover_end: Callback<()>,
    on_focus: Callback<Rc<CatalogTitleDto>>,
    on_keydown: Callback<(usize, KeyboardEvent)>,
    on_load_more: Callback<()>,
    on_retry: Callback<()>,
}

impl PartialEq for TitlesMainBodyProps {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.items, &other.items)
            && self.kind == other.kind
            && self.active_group_heading == other.active_group_heading
            && self.is_loading_initial == other.is_loading_initial
            && self.is_loading_more == other.is_loading_more
            && self.can_load_more == other.can_load_more
            && self.has_error == other.has_error
            && self.grid_scroll_ref == other.grid_scroll_ref
            && self.grid_ref == other.grid_ref
            && self.search_query == other.search_query
            && self.on_search == other.on_search
            && self.sort == other.sort
            && self.on_sort == other.on_sort
            && self.on_open == other.on_open
            && self.on_hover_start == other.on_hover_start
            && self.on_hover_end == other.on_hover_end
            && self.on_focus == other.on_focus
            && self.on_keydown == other.on_keydown
            && self.on_load_more == other.on_load_more
            && self.on_retry == other.on_retry
    }
}

#[component]
fn TitlesMainBody(props: &TitlesMainBodyProps) -> Html {
    let translate = use_translation();
    // Only the search at the start: later ones come from the field itself.
    let first_search = use_memo(props.kind, |_| props.search_query.clone().unwrap_or_default());
    let first_regex = first_search.regex;
    let first_text = Some(first_search.text.clone()).filter(|text| !text.is_empty());
    let fields = {
        let translate = translate.clone();
        use_memo((props.kind, translate.t("LABEL.TITLE")), move |_| {
            let option = |field: SearchField| {
                let (key, sign) = field.label();
                let label = format!("{} {sign}", translate.t(key));
                DropDownOption::new(field.id(), Html::from(label.trim()), field == first_search.field)
            };
            SearchField::ALL.into_iter().map(option).collect::<Vec<_>>()
        })
    };
    let sorts = {
        let translate = translate.clone();
        use_memo((props.sort, translate.t("LABEL.SORT")), move |(active, _)| {
            let option = |sort: TitleSort| {
                DropDownOption::new(&sort.id(), Html::from(translate.t(sort.label_key())), sort == *active)
            };
            TitleSort::ALL.into_iter().map(option).collect::<Vec<_>>()
        })
    };
    html! {
        <>
            <div class="tp__web-titles__toolbar">
                <h2 class="tp__web-titles__group-heading">{ &props.active_group_heading }</h2>
                <div class="tp__web-titles__search">
                    <Search
                        key={format!("search-{:?}", props.kind)}
                        min_length={1}
                        options={Some(fields)}
                        multi_fields={false}
                        value={first_text}
                        value_is_regex={first_regex}
                        onsearch={Some(props.on_search.clone())}
                    />
                </div>
                <div class="tp__web-titles__sort">
                    <Select
                        name="web-player-titles-sort"
                        aria_label={Some(translate.t("LABEL.SORT"))}
                        options={sorts}
                        on_select={props.on_sort.clone()}
                    />
                </div>
            </div>
            <div class="tp__web-titles__grid-scroll" ref={props.grid_scroll_ref.clone()}>
                <TitlesGrid
                    kind={props.kind}
                    items={Rc::clone(&props.items)}
                    is_loading_initial={props.is_loading_initial}
                    is_loading_more={props.is_loading_more}
                    can_load_more={props.can_load_more}
                    has_error={props.has_error}
                    grid_ref={props.grid_ref.clone()}
                    on_open={props.on_open.clone()}
                    on_hover_start={props.on_hover_start.clone()}
                    on_hover_end={props.on_hover_end.clone()}
                    on_focus={props.on_focus.clone()}
                    on_keydown={props.on_keydown.clone()}
                    on_load_more={props.on_load_more.clone()}
                    on_retry={props.on_retry.clone()}
                />
            </div>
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
    preview: &TitlePreviewHandle,
    selected_group: UseStateHandle<Option<String>>,
    search_query: UseStateHandle<Option<TitleSearch>>,
    selected_detail: UseStateHandle<Option<Rc<CatalogTitleDto>>>,
) -> UseStateHandle<Rc<Vec<CatalogGroupDto>>> {
    let groups = use_state(|| Rc::new(Vec::<CatalogGroupDto>::new()));
    let groups_guard = use_mut_ref(RequestGuard::new);
    let groups_handle = groups.clone();
    let preview = preview.clone();
    use_effect_with(kind, move |kind| {
        let kind = *kind;
        let gen = groups_guard.borrow_mut().begin();
        preview.emit(TitlePreviewEvent::Reset);
        selected_group.set(None);
        search_query.set(None);
        selected_detail.set(None);
        groups_handle.set(Rc::new(Vec::new()));
        spawn_local(async move {
            let loaded = service.get_groups(kind).await.ok().flatten().unwrap_or_default();
            if groups_guard.borrow().is_current(gen) {
                groups_handle.set(Rc::new(loaded));
            }
        });
        || ()
    });
    groups
}

#[derive(Clone)]
struct CardNavHandles {
    is_rtl: bool,
    paging: Rc<RefCell<CatalogPagingState>>,
    selected_detail: UseStateHandle<Option<Rc<CatalogTitleDto>>>,
    grid_scroll_ref: NodeRef,
    grid_ref: NodeRef,
    saved_scroll_top: Rc<RefCell<i32>>,
    saved_window_scroll_y: Rc<RefCell<f64>>,
    saved_focus_id: Rc<RefCell<Option<u32>>>,
}

#[derive(Clone)]
struct CardCallbacks {
    open: Callback<Rc<CatalogTitleDto>>,
    hover_start: Callback<Rc<CatalogTitleDto>>,
    hover_end: Callback<()>,
    focus: Callback<Rc<CatalogTitleDto>>,
    keydown: Callback<(usize, KeyboardEvent)>,
}

#[hook]
fn use_card_callbacks(kind: TitleKind, preview: &TitlePreviewHandle, nav: CardNavHandles) -> CardCallbacks {
    let is_rtl_ref = use_mut_ref(|| nav.is_rtl);
    *is_rtl_ref.borrow_mut() = nav.is_rtl;

    let hover_start = {
        let preview = preview.clone();
        use_callback(kind, move |item: Rc<CatalogTitleDto>, _| {
            preview.emit(TitlePreviewEvent::HoverStart(item));
        })
    };
    let hover_end = {
        let preview = preview.clone();
        use_callback(kind, move |(), _| {
            preview.emit(TitlePreviewEvent::HoverEnd);
        })
    };
    let focus = {
        let preview = preview.clone();
        use_callback(kind, move |item: Rc<CatalogTitleDto>, _| {
            preview.emit(TitlePreviewEvent::Focus(item));
        })
    };
    let open = {
        let preview = preview.clone();
        let selected_detail = nav.selected_detail;
        let grid_scroll_ref = nav.grid_scroll_ref;
        let saved_scroll_top = nav.saved_scroll_top;
        let saved_window_scroll_y = nav.saved_window_scroll_y;
        let saved_focus_id = nav.saved_focus_id;
        use_callback(kind, move |item: Rc<CatalogTitleDto>, _| {
            preview.emit(TitlePreviewEvent::OpenDetail(Rc::clone(&item)));
            // A title opened from the details of another one keeps the place in the grid.
            if let Some(grid) = grid_scroll_ref.cast::<HtmlElement>() {
                *saved_scroll_top.borrow_mut() = grid.scroll_top();
                *saved_window_scroll_y.borrow_mut() = window().and_then(|win| win.scroll_y().ok()).unwrap_or(0.0);
                *saved_focus_id.borrow_mut() = Some(item.virtual_id);
            }
            selected_detail.set(Some(item));
        })
    };
    let keydown = {
        let grid_ref = nav.grid_ref;
        let paging = nav.paging;
        use_callback(kind, move |(index, event): (usize, KeyboardEvent), _| {
            let Some(nav_key) = GridNavKey::from_key(&event.key()) else {
                return;
            };
            let Some(grid) = grid_ref.cast::<Element>() else {
                return;
            };
            let count = paging.borrow().items.len();
            let cols = measure_grid_columns(&grid);
            let is_rtl = *is_rtl_ref.borrow();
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

    CardCallbacks { open, hover_start, hover_end, focus, keydown }
}

#[hook]
fn use_page_callbacks(
    kind: TitleKind,
    service: &Rc<WebCatalogService>,
    paging: &Rc<RefCell<CatalogPagingState>>,
    paging_tick: &UseStateHandle<u64>,
    on_first_page: &Callback<Option<Rc<CatalogTitleDto>>>,
) -> (Callback<()>, Callback<()>) {
    let load_more = {
        let service = Rc::clone(service);
        let paging = Rc::clone(paging);
        let paging_tick = paging_tick.clone();
        let on_first_page = on_first_page.clone();
        use_callback(kind, move |(), _| {
            fetch_next_page(Rc::clone(&service), Rc::clone(&paging), paging_tick.clone(), on_first_page.clone());
        })
    };
    let retry = {
        let service = Rc::clone(service);
        let paging = Rc::clone(paging);
        let paging_tick = paging_tick.clone();
        let on_first_page = on_first_page.clone();
        use_callback(kind, move |(), _| {
            if paging.borrow_mut().retry() {
                fetch_next_page(Rc::clone(&service), Rc::clone(&paging), paging_tick.clone(), on_first_page.clone());
            }
        })
    };
    (load_more, retry)
}

#[hook]
fn use_filter_callbacks(
    kind: TitleKind,
    selected_group: &UseStateHandle<Option<String>>,
    search_query: &UseStateHandle<Option<TitleSearch>>,
) -> (Callback<String>, Callback<SearchRequest>) {
    let selected_group_ref = use_mut_ref(|| (**selected_group).clone());
    *selected_group_ref.borrow_mut() = (**selected_group).clone();
    let search_query_ref = use_mut_ref(|| (**search_query).clone());
    *search_query_ref.borrow_mut() = (**search_query).clone();

    let select_group = {
        let selected_group = selected_group.clone();
        use_callback(kind, move |name: String, _| {
            let next = if name.is_empty() { None } else { Some(name) };
            if *selected_group_ref.borrow() != next {
                selected_group.set(next);
            }
        })
    };
    let search = {
        let search_query = search_query.clone();
        use_callback(kind, move |request: SearchRequest, _| {
            let Ok(next) = TitleSearch::from_request(&request) else { return };
            if *search_query_ref.borrow() != next {
                search_query.set(next);
            }
        })
    };
    (select_group, search)
}

#[derive(Clone)]
struct DetailCallbacks {
    back: Callback<()>,
    backdrop: Callback<Option<BackdropImage>>,
    cache: Callback<(TitleKind, u32, CachedTitleDetails)>,
}

#[hook]
fn use_detail_callbacks(
    kind: TitleKind,
    preview: &TitlePreviewHandle,
    selected_detail: &UseStateHandle<Option<Rc<CatalogTitleDto>>>,
) -> DetailCallbacks {
    let back = {
        let selected_detail = selected_detail.clone();
        use_callback(kind, move |(), _| selected_detail.set(None))
    };
    let backdrop = {
        let preview = preview.clone();
        use_callback(kind, move |image: Option<BackdropImage>, _| {
            preview.emit(TitlePreviewEvent::DetailBackdrop(image));
        })
    };
    let cache = {
        let preview = preview.clone();
        use_callback(kind, move |(detail_kind, virtual_id, details): (TitleKind, u32, CachedTitleDetails), _| {
            preview.emit(TitlePreviewEvent::DetailCache(detail_kind, virtual_id, details));
        })
    };
    DetailCallbacks { back, backdrop, cache }
}

#[derive(Clone)]
struct PagingLoaderArgs {
    service: Rc<WebCatalogService>,
    kind: TitleKind,
    selected_group: Option<String>,
    search_query: Option<TitleSearch>,
    sort: TitleSort,
    paging: Rc<RefCell<CatalogPagingState>>,
    paging_tick: UseStateHandle<u64>,
    grid_scroll_ref: NodeRef,
    preview: TitlePreviewHandle,
    on_first_page: Callback<Option<Rc<CatalogTitleDto>>>,
}

#[hook]
fn use_paging_loader(args: PagingLoaderArgs) {
    let service = args.service;
    let paging = args.paging;
    let paging_tick = args.paging_tick;
    let grid_scroll_ref = args.grid_scroll_ref;
    let preview = args.preview;
    let on_first_page = args.on_first_page;
    let query = CatalogQueryKey::new(args.kind, args.selected_group, args.search_query, args.sort);
    use_effect_with(query, move |query| {
        let changed = paging.borrow_mut().reset_query(query.clone());
        let should_load = changed || (paging.borrow().items.is_empty() && paging.borrow().next_offset == Some(0));
        if changed {
            preview.emit(TitlePreviewEvent::Reset);
            if let Some(scroller) = grid_scroll_ref.cast::<HtmlElement>() {
                scroller.set_scroll_top(0);
            }
        }
        if should_load {
            // The old titles go at once, also while their last page still blocks the next request.
            paging_tick.set((*paging_tick).wrapping_add(1));
            fetch_next_page(Rc::clone(&service), paging.clone(), paging_tick.clone(), on_first_page);
        }
        || ()
    });
}

struct TitlesViewRender {
    kind: TitleKind,
    on_play: Callback<PlayRequest>,
    preview_handle: TitlePreviewHandle,
    groups: Rc<Vec<CatalogGroupDto>>,
    selected_group: Option<String>,
    active_group_heading: String,
    search_query: Option<TitleSearch>,
    sort: TitleSort,
    on_sort: Callback<(String, DropDownSelection)>,
    selected_detail: Option<Rc<CatalogTitleDto>>,
    progress_refresh_tick: u64,
    covered: bool,
    paging: Rc<RefCell<CatalogPagingState>>,
    grid_scroll_ref: NodeRef,
    grid_ref: NodeRef,
    select_group: Callback<String>,
    search: Callback<SearchRequest>,
    load_more: Callback<()>,
    retry: Callback<()>,
    card_cb: CardCallbacks,
    detail_cb: DetailCallbacks,
}

fn render_titles_view(v: TitlesViewRender) -> Html {
    let snap = v.paging.borrow();
    let (is_loading_initial, is_loading_more, can_load_more, has_error, items) =
        (snap.is_loading_initial(), snap.is_loading_more(), snap.can_load_more(), snap.error, Rc::clone(&snap.items));
    drop(snap);

    let detail_poster = v.selected_detail.as_ref().and_then(|title| title.poster.clone());
    let sidebar = if v.selected_detail.is_none() {
        html! { <GroupsRail groups={v.groups} selected_group={v.selected_group} on_select={v.select_group} /> }
    } else {
        Html::default()
    };

    html! {
        <TitlePreviewStage
            kind={v.kind}
            handle={v.preview_handle}
            detail_mode={v.selected_detail.is_some()}
            {detail_poster}
            {sidebar}
        >
            if let Some(detail_title) = v.selected_detail.as_ref() {
                <TitleDetails
                    kind={v.kind}
                    virtual_id={detail_title.virtual_id}
                    initial_title={Some((**detail_title).clone())}
                    progress_refresh_tick={v.progress_refresh_tick}
                    covered={v.covered}
                    on_back={v.detail_cb.back}
                    on_play={v.on_play}
                    on_backdrop={Some(v.detail_cb.backdrop)}
                    on_cache_details={Some(v.detail_cb.cache)}
                    on_open_title={Some(v.card_cb.open.clone())}
                />
            } else {
                <TitlesMainBody
                    kind={v.kind}
                    search_query={v.search_query}
                    active_group_heading={v.active_group_heading}
                    {items}
                    {is_loading_initial}
                    {is_loading_more}
                    {can_load_more}
                    {has_error}
                    grid_scroll_ref={v.grid_scroll_ref}
                    grid_ref={v.grid_ref}
                    on_search={v.search}
                    sort={v.sort}
                    on_sort={v.on_sort}
                    on_open={v.card_cb.open}
                    on_hover_start={v.card_cb.hover_start}
                    on_hover_end={v.card_cb.hover_end}
                    on_focus={v.card_cb.focus}
                    on_keydown={v.card_cb.keydown}
                    on_load_more={v.load_more}
                    on_retry={v.retry}
                />
            }
        </TitlePreviewStage>
    }
}

/// Movie and series browse page with backdrop preview, group sidebar, search, and paged poster grid.
#[component]
pub fn TitlesView(props: &TitlesViewProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let catalog_service = use_memo((), |()| Rc::new(WebCatalogService::new()));
    let preview_handle = use_memo((), |()| TitlePreviewHandle::new());
    let selected_group = use_state(|| None::<String>);
    let search_query = use_state(|| None::<TitleSearch>);
    let sort =
        use_state(|| get_local_storage_item(SORT_KEY).and_then(|id| TitleSort::from_id(&id)).unwrap_or_default());
    let on_sort = {
        let sort = sort.setter();
        use_callback((), move |(_, selection): (String, DropDownSelection), ()| {
            let DropDownSelection::Single(id) = selection else { return };
            if let Some(next) = TitleSort::from_id(&id) {
                set_local_storage_item(SORT_KEY, &id);
                sort.set(next);
            }
        })
    };
    let paging = use_mut_ref(|| CatalogPagingState::new(props.kind));
    let paging_tick = use_state(|| 0u64);
    let selected_detail = use_state(|| props.open_virtual_id.map(stub_title));
    let grid_scroll_ref = use_node_ref();
    let grid_ref = use_node_ref();
    let saved_scroll_top = use_mut_ref(|| 0i32);
    let saved_window_scroll_y = use_mut_ref(|| 0.0f64);
    let saved_focus_id = use_mut_ref(|| None::<u32>);

    let groups = use_groups_loader(
        Rc::clone(&catalog_service),
        props.kind,
        &preview_handle,
        selected_group.clone(),
        search_query.clone(),
        selected_detail.clone(),
    );
    // After the groups loader, which clears the detail on a kind change: an id to open wins on mount.
    {
        let set_detail = selected_detail.setter();
        use_effect_with(props.open_virtual_id, move |open_virtual_id| {
            set_detail.set((*open_virtual_id).map(stub_title));
            || ()
        });
    }
    let on_first_page = {
        let preview = (*preview_handle).clone();
        use_callback(props.kind, move |first: Option<Rc<CatalogTitleDto>>, _| {
            preview.emit(TitlePreviewEvent::FirstPage(first));
        })
    };
    let card_cb = use_card_callbacks(
        props.kind,
        &preview_handle,
        CardNavHandles {
            is_rtl: locale.dir == "rtl",
            paging: paging.clone(),
            selected_detail: selected_detail.clone(),
            grid_scroll_ref: grid_scroll_ref.clone(),
            grid_ref: grid_ref.clone(),
            saved_scroll_top: saved_scroll_top.clone(),
            saved_window_scroll_y: saved_window_scroll_y.clone(),
            saved_focus_id: saved_focus_id.clone(),
        },
    );
    let (load_more, retry) = use_page_callbacks(props.kind, &catalog_service, &paging, &paging_tick, &on_first_page);
    let (select_group, search) = use_filter_callbacks(props.kind, &selected_group, &search_query);
    let detail_cb = use_detail_callbacks(props.kind, &preview_handle, &selected_detail);

    use_paging_loader(PagingLoaderArgs {
        service: Rc::clone(&catalog_service),
        kind: props.kind,
        selected_group: (*selected_group).clone(),
        search_query: (*search_query).clone(),
        sort: *sort,
        paging: paging.clone(),
        paging_tick: paging_tick.clone(),
        grid_scroll_ref: grid_scroll_ref.clone(),
        preview: (*preview_handle).clone(),
        on_first_page,
    });
    use_restore_grid_scroll_and_focus(ScrollFocusRestore {
        detail_open: selected_detail.is_some(),
        grid_scroll_ref: grid_scroll_ref.clone(),
        grid_ref: grid_ref.clone(),
        saved_scroll_top,
        saved_window_scroll_y,
        saved_focus_id,
    });

    let _tick = *paging_tick;
    let active_group_heading = (*selected_group).clone().unwrap_or_else(|| translate.t("LABEL.ALL"));
    render_titles_view(TitlesViewRender {
        kind: props.kind,
        on_play: props.on_play.clone(),
        preview_handle: (*preview_handle).clone(),
        groups: Rc::clone(&groups),
        selected_group: (*selected_group).clone(),
        active_group_heading,
        search_query: (*search_query).clone(),
        sort: *sort,
        on_sort,
        selected_detail: (*selected_detail).clone(),
        progress_refresh_tick: props.progress_refresh_tick,
        covered: props.covered,
        paging,
        grid_scroll_ref,
        grid_ref,
        select_group,
        search,
        load_more,
        retry,
        card_cb,
        detail_cb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dto(virtual_id: u32) -> CatalogTitleDto {
        CatalogTitleDto {
            virtual_id,
            title: format!("Title {virtual_id}"),
            group: "Drama".to_string(),
            poster: Some(format!("https://img.example/{virtual_id}.jpg")),
            rating: Some(7.5),
            year: Some(2024),
            added: None,
        }
    }

    #[derive(Clone)]
    struct SharedCardCallbacks {
        on_open: Callback<Rc<CatalogTitleDto>>,
        on_hover_start: Callback<Rc<CatalogTitleDto>>,
        on_hover_end: Callback<()>,
        on_focus: Callback<Rc<CatalogTitleDto>>,
        on_keydown: Callback<(usize, KeyboardEvent)>,
    }

    impl SharedCardCallbacks {
        fn new() -> Self {
            Self {
                on_open: Callback::noop(),
                on_hover_start: Callback::noop(),
                on_hover_end: Callback::noop(),
                on_focus: Callback::noop(),
                on_keydown: Callback::noop(),
            }
        }

        fn props(&self, item: Rc<CatalogTitleDto>, index: usize) -> PosterCardProps {
            PosterCardProps {
                item,
                index,
                on_open: self.on_open.clone(),
                on_hover_start: self.on_hover_start.clone(),
                on_hover_end: self.on_hover_end.clone(),
                on_focus: self.on_focus.clone(),
                on_keydown: self.on_keydown.clone(),
            }
        }
    }

    #[test]
    fn poster_card_props_compare_item_by_pointer_and_check_index_and_callbacks() {
        let shared = Rc::new(sample_dto(42));
        let callbacks = SharedCardCallbacks::new();
        let base = callbacks.props(Rc::clone(&shared), 0);
        let same_ptr = callbacks.props(Rc::clone(&shared), 0);
        assert!(base == same_ptr);

        // Equal DTO payload behind a separate Rc must not compare equal.
        let different_rc = callbacks.props(Rc::new(sample_dto(42)), 0);
        assert!(base != different_rc);

        let different_index = callbacks.props(Rc::clone(&shared), 1);
        assert!(base != different_index);

        let mut different_cb = callbacks.props(Rc::clone(&shared), 0);
        different_cb.on_open = Callback::from(|_| ());
        assert!(base != different_cb);
    }

    #[test]
    fn titles_grid_props_compare_items_by_pointer() {
        let list_a = Rc::new(vec![Rc::new(sample_dto(1))]);
        let list_b = Rc::new(vec![Rc::new(sample_dto(1))]);
        let grid_ref = NodeRef::default();
        let callbacks = SharedCardCallbacks::new();
        let on_load_more = Callback::noop();
        let on_retry = Callback::noop();
        let make = |items| TitlesGridProps {
            kind: TitleKind::Movies,
            items,
            is_loading_initial: false,
            is_loading_more: false,
            can_load_more: true,
            has_error: false,
            grid_ref: grid_ref.clone(),
            on_open: callbacks.on_open.clone(),
            on_hover_start: callbacks.on_hover_start.clone(),
            on_hover_end: callbacks.on_hover_end.clone(),
            on_focus: callbacks.on_focus.clone(),
            on_keydown: callbacks.on_keydown.clone(),
            on_load_more: on_load_more.clone(),
            on_retry: on_retry.clone(),
        };

        assert!(make(Rc::clone(&list_a)) == make(Rc::clone(&list_a)));
        assert!(make(list_a) != make(list_b));
    }
}
