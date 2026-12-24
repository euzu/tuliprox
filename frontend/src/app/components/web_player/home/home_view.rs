use super::{
    super::{
        titles::{search_query_from_request, PlayRequest},
        WebPlayerWatching,
    },
    model::{
        active_search_query, catalog_entry, continue_entry, favourite_entry, is_forbidden_error, search_has_results,
        search_result_cards, search_sections, HomeAction, HomeCardEntry, HomePageState, HomeRowKind, HomeSearchState,
        RowStatus, RowUpdate, SearchResultCards, SearchSectionKind,
    },
    row::HomeRow,
};
use crate::{
    app::components::{LoadingIndicator, NoContent, Search},
    error::Error,
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{TitleKind, WebHomeService, HOME_ROW_LIMIT, HOME_SEARCH_LIMIT},
};
use shared::model::{CatalogTitleDto, ContinueWatchingItemDto, PlayerFavouritesPageDto, SearchRequest};
use std::{cell::RefCell, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerHomeProps {
    pub on_open_movie: Callback<u32>,
    pub on_open_series: Callback<u32>,
}

fn continue_entries(items: &[ContinueWatchingItemDto]) -> Rc<Vec<Rc<HomeCardEntry>>> {
    Rc::new(items.iter().map(|item| Rc::new(continue_entry(item))).collect())
}

fn favourite_entries(page: &PlayerFavouritesPageDto) -> Rc<Vec<Rc<HomeCardEntry>>> {
    Rc::new(page.items.iter().map(|item| Rc::new(favourite_entry(item))).collect())
}

fn catalog_entries(kind: TitleKind, items: &[CatalogTitleDto]) -> Rc<Vec<Rc<HomeCardEntry>>> {
    Rc::new(items.iter().map(|item| Rc::new(catalog_entry(kind, item))).collect())
}

fn section_items(cards: &SearchResultCards, kind: SearchSectionKind) -> Rc<Vec<Rc<HomeCardEntry>>> {
    match kind {
        SearchSectionKind::Channels => Rc::clone(&cards.channels),
        SearchSectionKind::Movies => Rc::clone(&cards.movies),
        SearchSectionKind::Series => Rc::clone(&cards.series),
    }
}

struct SearchRender {
    translate: YewI18n,
    result: Option<Rc<SearchResultCards>>,
    failed: bool,
    is_rtl: bool,
    on_retry: Callback<()>,
    on_activate: Callback<HomeAction>,
}

fn render_search_content(v: SearchRender) -> Html {
    if v.failed {
        return html! {
            <NoContent
                icon="Error"
                text={v.translate.t("LABEL.WEB_PLAYER_LOAD_FAILED")}
                action_label={v.translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={v.on_retry.clone()}
            />
        };
    }
    let Some(cards) = v.result else {
        return html! {
            <div class="tp__web-player-home__status">
                <LoadingIndicator loading={true} />
            </div>
        };
    };
    if !search_has_results(&cards) {
        return html! {
            <NoContent icon="Search" text={v.translate.t("LABEL.WEB_PLAYER_HOME_SEARCH_EMPTY")} />
        };
    }
    html! {
        <>
            { for search_sections(&cards).into_iter().map(|kind| {
                let items = section_items(&cards, kind);
                html! {
                    <HomeRow
                        key={kind.title_key()}
                        heading={v.translate.t(kind.title_key())}
                        status={RowStatus::Loaded(items.len())}
                        {items}
                        is_rtl={v.is_rtl}
                        on_activate={v.on_activate.clone()}
                    />
                }
            }) }
        </>
    }
}

struct RowsRender {
    translate: YewI18n,
    page: HomePageState,
    is_rtl: bool,
    on_retry: Callback<HomeRowKind>,
    on_activate: Callback<HomeAction>,
}

fn render_rows_content(v: RowsRender) -> Html {
    html! {
        <>
            { for v.page.visible_rows().into_iter().map(|kind| {
                let row = v.page.row(kind);
                html! {
                    <HomeRow
                        key={kind.title_key()}
                        heading={v.translate.t(kind.title_key())}
                        status={row.status}
                        items={Rc::clone(&row.items)}
                        is_rtl={v.is_rtl}
                        retry={kind}
                        on_retry={v.on_retry.clone()}
                        on_activate={v.on_activate.clone()}
                    />
                }
            }) }
        </>
    }
}

type RowItems = Rc<Vec<Rc<HomeCardEntry>>>;

/// Items of one row; `Ok(None)` when the user may not see it.
async fn fetch_row(service: &WebHomeService, kind: HomeRowKind) -> Result<Option<RowItems>, Error> {
    Ok(match kind {
        HomeRowKind::ContinueWatching => match service.continue_watching(HOME_ROW_LIMIT).await {
            Err(err) if is_forbidden_error(&err) => None,
            items => Some(continue_entries(&items?.unwrap_or_default())),
        },
        HomeRowKind::Favourites => service.favourites(None, 0, HOME_ROW_LIMIT).await?.as_ref().map(favourite_entries),
        HomeRowKind::NewestMovies => {
            Some(catalog_entries(TitleKind::Movies, &service.newest_movies(HOME_ROW_LIMIT).await?.unwrap_or_default()))
        }
        HomeRowKind::NewestSeries => {
            Some(catalog_entries(TitleKind::Series, &service.newest_series(HOME_ROW_LIMIT).await?.unwrap_or_default()))
        }
    })
}

#[hook]
fn use_search_loader(
    service: Rc<WebHomeService>,
    search_state: Rc<RefCell<HomeSearchState>>,
    render_tick: UseStateHandle<u64>,
    query: Option<String>,
    retry_tick: u64,
) {
    use_effect_with((query.clone(), retry_tick), move |(query, _retry_tick)| {
        let generation = search_state.borrow_mut().begin(query.as_deref().unwrap_or_default());
        let next_render = (*render_tick).wrapping_add(1);
        render_tick.set(next_render);
        if let (Some(generation), Some(query_text)) = (generation, query.clone()) {
            spawn_local(async move {
                let fetched = service.search(&query_text, HOME_SEARCH_LIMIT).await;
                let cards = fetched.ok().flatten().map(|dto| Rc::new(search_result_cards(&dto)));
                if search_state.borrow_mut().finish(generation, cards) {
                    let next_render = (*render_tick).wrapping_add(1);
                    render_tick.set(next_render);
                }
            });
        }
        || ()
    });
}

struct HomeRender {
    translate: YewI18n,
    page: HomePageState,
    search: HomeSearchState,
    search_active: bool,
    is_rtl: bool,
    on_retry: Callback<HomeRowKind>,
    retry_search: Callback<()>,
    on_activate: Callback<HomeAction>,
}

fn render_home_content(v: HomeRender) -> Html {
    if v.search_active {
        return render_search_content(SearchRender {
            translate: v.translate,
            result: v.search.result.clone(),
            failed: v.search.failed,
            is_rtl: v.is_rtl,
            on_retry: v.retry_search,
            on_activate: v.on_activate,
        });
    }
    if v.page.shows_empty_state() {
        return html! {
            <NoContent icon="Gallery" text={v.translate.t("LABEL.WEB_PLAYER_HOME_EMPTY")} />
        };
    }
    render_rows_content(RowsRender {
        translate: v.translate,
        page: v.page,
        is_rtl: v.is_rtl,
        on_retry: v.on_retry,
        on_activate: v.on_activate,
    })
}

/// Home page of the web player: unified search on top, then the sideways shelves.
#[component]
pub fn WebPlayerHome(props: &WebPlayerHomeProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let is_rtl = locale.dir == "rtl";
    let service = use_memo((), |()| Rc::new(WebHomeService::new()));
    let page = use_reducer(HomePageState::default);
    let playing = use_state(|| None::<PlayRequest>);
    let search_tick = use_state(|| 0u64);
    let search_input = use_state(|| None::<String>);
    let search_state = use_mut_ref(HomeSearchState::default);
    let search_render_tick = use_state(|| 0u64);

    let search_input_ref = use_mut_ref(|| (*search_input).clone());
    *search_input_ref.borrow_mut() = (*search_input).clone();
    let on_search = {
        let set_input = search_input.setter();
        let mirror = search_input_ref.clone();
        use_callback((), move |request: SearchRequest, ()| {
            let next = search_query_from_request(&request).and_then(|query| active_search_query(&query));
            if *mirror.borrow() != next {
                *mirror.borrow_mut() = next.clone();
                set_input.set(next);
            }
        })
    };

    let on_load = {
        let (service, page) = (Rc::clone(&service), page.dispatcher());
        use_callback((), move |kind: HomeRowKind, ()| {
            let (service, page) = (Rc::clone(&service), page.clone());
            page.dispatch(RowUpdate { kind, status: RowStatus::Loading, items: Rc::default() });
            spawn_local(async move {
                let (status, items) = match fetch_row(&service, kind).await {
                    Ok(Some(items)) => (RowStatus::Loaded(items.len()), items),
                    Ok(None) => (RowStatus::Hidden, Rc::default()),
                    Err(_) => (RowStatus::Failed, Rc::default()),
                };
                page.dispatch(RowUpdate { kind, status, items });
            });
        })
    };
    {
        let on_load = on_load.clone();
        use_effect_with((), move |()| HomeRowKind::ORDER.into_iter().for_each(|kind| on_load.emit(kind)));
    }
    let retry_search = {
        let search_tick = search_tick.clone();
        Callback::from(move |()| search_tick.set(search_tick.wrapping_add(1)))
    };

    let on_activate = {
        let open_movie = props.on_open_movie.clone();
        let open_series = props.on_open_series.clone();
        let set_playing = playing.setter();
        use_callback((open_movie.clone(), open_series.clone()), move |action: HomeAction, _| match action {
            HomeAction::OpenTitle { kind: TitleKind::Movies, virtual_id } => open_movie.emit(virtual_id),
            HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id } => open_series.emit(virtual_id),
            HomeAction::Play(request) => set_playing.set(Some(request)),
        })
    };
    let on_back = {
        let (set_playing, on_load) = (playing.setter(), on_load.clone());
        Callback::from(move |()| {
            set_playing.set(None);
            on_load.emit(HomeRowKind::ContinueWatching);
        })
    };

    use_search_loader(
        Rc::clone(&service),
        search_state.clone(),
        search_render_tick.clone(),
        (*search_input).clone(),
        *search_tick,
    );

    let _render_tick = *search_render_tick;
    let search_snapshot = search_state.borrow().clone();
    let page_snapshot = (*page).clone();
    let content = render_home_content(HomeRender {
        translate: translate.clone(),
        page: page_snapshot,
        search: search_snapshot,
        search_active: search_input.is_some(),
        is_rtl,
        on_retry: on_load,
        retry_search,
        on_activate: on_activate.clone(),
    });

    html! {
        <div class="tp__web-player-page">
            <div class="tp__web-player-page__catalog" hidden={playing.is_some()}>
                <div class="tp__web-player-home">
                    <div class="tp__web-player-home__search">
                        <Search min_length={1} onsearch={Some(on_search.clone())} />
                    </div>
                    <div class="tp__web-player-home__scroll">
                        { content }
                    </div>
                </div>
            </div>
            if let Some(request) = &*playing {
                <WebPlayerWatching request={request.clone()} {on_back} />
            }
        </div>
    }
}
