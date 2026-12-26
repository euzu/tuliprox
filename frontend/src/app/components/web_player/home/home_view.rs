use super::{
    super::{
        live_sport_cards,
        progress::WebProgressGate,
        recordings::{use_recording_progress, use_recordings_feed},
        titles::{search_query_from_request, PlayRequest},
        WebPlayerWatching,
    },
    model::{
        active_search_query, catalog_entry, continue_entry, favourite_entry, is_forbidden_error, live_sport_entry,
        newest_recording_entries, search_has_results, search_result_cards, search_sections, HomeAction, HomeCardEntry,
        HomePageState, HomeRowGuards, HomeRowKind, HomeSearchState, OnNowGuide, RowStatus, RowUpdate,
        SearchResultCards, SearchSectionKind, ShelfRow,
    },
    row::HomeRow,
};
use crate::{
    app::components::{LoadingIndicator, NoContent, Search},
    error::Error,
    hooks::use_service_context,
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{
        CatalogPageFilter, PlayerEventsRequest, TitleKind, WebCatalogService, WebHomeService, WebLiveService,
        WebProgressService, WebSportsService, HOME_ROW_LIMIT, HOME_SEARCH_LIMIT,
    },
};
use gloo_events::EventListener;
use gloo_timers::callback::Timeout;
use shared::model::{CatalogTitleDto, ContinueWatchingItemDto, PlayerFavouritesPageDto, SearchRequest};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerHomeProps {
    pub on_open_movie: Callback<u32>,
    pub on_open_series: Callback<u32>,
    /// Whether the caller may use the sports method; without it the live sports row stays hidden.
    pub sports_available: bool,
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
                        heading={v.translate.t(row.title_key)}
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

/// Newest titles, or the first ones of the playlist when the source tells no dates.
async fn fetch_titles(service: &WebHomeService, kind: TitleKind) -> Result<ShelfRow, Error> {
    let (dated, plain) = match kind {
        TitleKind::Movies => (HomeRowKind::NewestMovies.title_key(), "LABEL.WEB_PLAYER_MOVIES"),
        TitleKind::Series => (HomeRowKind::NewestSeries.title_key(), "LABEL.SERIES"),
    };
    let newest = service.newest(kind, HOME_ROW_LIMIT).await?.unwrap_or_default();
    if !newest.is_empty() {
        return Ok(ShelfRow::loaded(dated, catalog_entries(kind, &newest)));
    }
    let page = WebCatalogService::new().get_titles_page(kind, CatalogPageFilter::default(), 0, HOME_ROW_LIMIT).await?;
    Ok(ShelfRow::loaded(plain, page.map(|page| catalog_entries(kind, &page.items)).unwrap_or_default()))
}

/// How far ahead the programmes of the on-now row are read.
const ON_NOW_GUIDE_SECS: i64 = 3600;
const ON_NOW_TICK_MS: u32 = 60_000;
/// Time in the background after which the continue row is read again.
const REFRESH_AFTER_AWAY_MS: f64 = 30_000.0;

fn document_hidden() -> bool { web_sys::window().and_then(|window| window.document()).is_some_and(|doc| doc.hidden()) }

/// The first live group and its first page of channels with the programmes of
/// the next hour; one card per channel with a programme running now.
async fn fetch_on_now(live: &WebLiveService) -> Result<ShelfRow, Error> {
    let groups = live.groups().await?.unwrap_or_default();
    let Some(first) = groups.first() else {
        return Ok(ShelfRow::loaded(HomeRowKind::OnNow.title_key(), Rc::default()));
    };
    let now = chrono::Utc::now().timestamp();
    let until = now + ON_NOW_GUIDE_SECS;
    let page = live.guide(Some(&first.name), None, None, 0, (now, until)).await?;
    let channels = page.map(|page| page.items).unwrap_or_default().into_iter().take(HOME_ROW_LIMIT).collect();
    Ok(ShelfRow::on_now(Rc::new(OnNowGuide { channels, until }), now))
}

/// Live sports with a channel, favourites first; a failed team list simply sorts without favourites.
/// Asks past the card count, so a favourite game is not cut off by the earliest cards.
async fn fetch_live_sports(sports: &WebSportsService) -> Result<ShelfRow, Error> {
    let answer = sports.player_events(&PlayerEventsRequest::live(100)).await.map_err(|_| Error::RequestError)?;
    let favourite_ids: HashSet<String> =
        sports.list_teams().await.ok().flatten().unwrap_or_default().into_iter().map(|team| team.id).collect();
    let cards = live_sport_cards(&answer.events, &favourite_ids);
    let entries = Rc::new(cards.iter().take(HOME_ROW_LIMIT).map(|card| Rc::new(live_sport_entry(card))).collect());
    Ok(ShelfRow::loaded(HomeRowKind::LiveSports.title_key(), entries))
}

async fn fetch_row(
    service: &WebHomeService,
    live: &WebLiveService,
    gate: &WebProgressGate,
    sports: &WebSportsService,
    kind: HomeRowKind,
) -> Result<(ShelfRow, bool), Error> {
    let (items, complete) = match kind {
        HomeRowKind::ContinueWatching => {
            if gate.is_forbidden() {
                return Ok((ShelfRow::empty(kind, RowStatus::Hidden), true));
            }
            let saves_finished = gate.saves_done().await;
            match service.continue_watching(HOME_ROW_LIMIT).await {
                Err(err) if is_forbidden_error(&err) => {
                    gate.mark_forbidden();
                    return Ok((ShelfRow::empty(kind, RowStatus::Hidden), true));
                }
                items => (continue_entries(&items?.unwrap_or_default()), saves_finished),
            }
        }
        HomeRowKind::Favourites => {
            let page = service.favourites(None, 0, HOME_ROW_LIMIT).await?;
            (page.as_ref().map(favourite_entries).unwrap_or_default(), true)
        }
        HomeRowKind::NewestMovies => return fetch_titles(service, TitleKind::Movies).await.map(|row| (row, true)),
        HomeRowKind::NewestSeries => return fetch_titles(service, TitleKind::Series).await.map(|row| (row, true)),
        HomeRowKind::OnNow => return fetch_on_now(live).await.map(|row| (row, true)),
        HomeRowKind::LiveSports => return fetch_live_sports(sports).await.map(|row| (row, true)),
        // Recordings arrive through the snapshot feed, never through a fetch.
        HomeRowKind::Recordings => return Ok((ShelfRow::empty(kind, RowStatus::Hidden), true)),
    };
    Ok((ShelfRow::loaded(kind.title_key(), items), complete))
}

#[allow(clippy::too_many_arguments)]
async fn load_row(
    service: &WebHomeService,
    live: &WebLiveService,
    gate: &WebProgressGate,
    sports: &WebSportsService,
    page: &UseReducerDispatcher<HomePageState>,
    guards: &std::cell::RefCell<HomeRowGuards>,
    kind: HomeRowKind,
    generation: u64,
) {
    let is_current = || guards.borrow().is_current(kind, generation);
    let fetched = fetch_row(service, live, gate, sports, kind).await;
    if !is_current() {
        return;
    }
    let Ok((row, complete)) = fetched else {
        page.dispatch(RowUpdate::Set(kind, ShelfRow::empty(kind, RowStatus::Failed)));
        return;
    };
    page.dispatch(RowUpdate::Set(kind, row));
    if complete || gate.is_forbidden() {
        return;
    }
    gate.when_saves_done().await;
    if !is_current() {
        return;
    }
    if let Ok((refreshed, _)) = fetch_row(service, live, gate, sports, kind).await {
        if is_current() {
            page.dispatch(RowUpdate::Set(kind, refreshed));
        }
    }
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
    let fallback_gate = use_memo((), |()| WebProgressGate::default());
    let progress_gate = use_context::<WebProgressGate>().unwrap_or_else(|| (*fallback_gate).clone());
    let page = use_reducer(HomePageState::default);
    let playing = use_state(|| None::<PlayRequest>);
    let search_tick = use_state(|| 0u64);
    let search_input = use_state(|| None::<String>);
    let search_state = use_mut_ref(HomeSearchState::default);
    let search_render_tick = use_state(|| 0u64);
    let live_service = use_memo((), |()| Rc::new(WebLiveService::new()));
    let sports_service = use_memo((), |()| Rc::new(WebSportsService::new()));
    let services = use_service_context();
    let on_now_tick = use_state(|| 0u64);
    let covered = (*playing).is_some();
    let recordings_feed = use_recordings_feed(&services, 0, covered);
    let progress_service = use_memo((), |()| Rc::new(WebProgressService::new()));
    let recordings_progress = use_recording_progress(covered, 0, Rc::clone(&progress_service), progress_gate.clone());

    {
        let page = page.dispatcher();
        let tasks = recordings_feed.tasks.clone();
        let positions = Rc::clone(&recordings_progress.positions);
        let state = recordings_progress.state;
        let (failed, unavailable) = (recordings_feed.failed, recordings_feed.unavailable);
        use_effect_with((recordings_feed.version, Rc::clone(&positions), state, failed, unavailable), move |_| {
            let row = if unavailable {
                ShelfRow::empty(HomeRowKind::Recordings, RowStatus::Hidden)
            } else if let Some(tasks) = &tasks {
                ShelfRow::loaded(
                    HomeRowKind::Recordings.title_key(),
                    newest_recording_entries(tasks, &positions, state, HOME_ROW_LIMIT),
                )
            } else if failed {
                ShelfRow::empty(HomeRowKind::Recordings, RowStatus::Failed)
            } else {
                ShelfRow::empty(HomeRowKind::Recordings, RowStatus::Loading)
            };
            page.dispatch(RowUpdate::Set(HomeRowKind::Recordings, row));
            || ()
        });
    }

    let search_input_ref = use_mut_ref(|| (*search_input).clone());
    *search_input_ref.borrow_mut() = (*search_input).clone();
    let sports_mirror = use_mut_ref(|| props.sports_available);
    *sports_mirror.borrow_mut() = props.sports_available;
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

    let row_guards = use_mut_ref(HomeRowGuards::default);
    let on_load = {
        let sports: Rc<WebSportsService> = Rc::clone(&sports_service);
        let (service, live, gate, page, row_guards, ask_for_recordings) = (
            Rc::clone(&service),
            Rc::clone(&live_service),
            progress_gate.clone(),
            page.dispatcher(),
            row_guards.clone(),
            recordings_feed.on_retry.clone(),
        );
        use_callback((), move |kind: HomeRowKind, ()| {
            if kind == HomeRowKind::Recordings {
                // They come with the snapshots of the feed.
                return ask_for_recordings.emit(());
            }
            let (service, live, gate, page, guards, sports) = (
                Rc::clone(&service),
                Rc::clone(&live),
                gate.clone(),
                page.clone(),
                row_guards.clone(),
                Rc::clone(&sports),
            );
            let generation = guards.borrow_mut().begin(kind);
            page.dispatch(RowUpdate::Set(kind, ShelfRow::empty(kind, RowStatus::Loading)));
            spawn_local(async move {
                load_row(&service, &live, &gate, &sports, &page, &guards, kind, generation).await;
            });
        })
    };
    {
        let (on_load, row_guards) = (on_load.clone(), row_guards.clone());
        use_effect_with((), move |()| {
            let fetched = HomeRowKind::ORDER
                .into_iter()
                .filter(|kind| *kind != HomeRowKind::Recordings && *kind != HomeRowKind::LiveSports);
            fetched.for_each(|kind| on_load.emit(kind));
            move || {
                row_guards.borrow_mut().invalidate_all();
            }
        });
    }
    {
        // The live sports row loads once the capability is there; without it the row stays hidden.
        let on_load = on_load.clone();
        use_effect_with(props.sports_available, move |&available| {
            if available {
                on_load.emit(HomeRowKind::LiveSports);
            }
            || ()
        });
    }
    {
        // Moves the running programmes on every minute and reads the next hour when this one is over.
        let guide = page.row(HomeRowKind::OnNow).guide.clone();
        let (live, page, tick, guards) =
            (Rc::clone(&live_service), page.dispatcher(), on_now_tick.clone(), row_guards.clone());
        use_effect_with((guide.is_some(), covered, *on_now_tick), move |(_, covered, _)| {
            let guide = guide.filter(|_| !*covered);
            let timer = guide.is_some().then(|| Timeout::new(ON_NOW_TICK_MS, move || tick.set(tick.wrapping_add(1))));
            if let Some(guide) = guide.filter(|_| !document_hidden()) {
                let now = chrono::Utc::now().timestamp();
                if now < guide.until {
                    page.dispatch(RowUpdate::Set(HomeRowKind::OnNow, ShelfRow::on_now(guide, now)));
                } else {
                    let generation = guards.borrow_mut().begin(HomeRowKind::OnNow);
                    let guards = guards.clone();
                    spawn_local(async move {
                        // Without an answer the kept guide shows its channels plainly until the next minute asks again.
                        let row = fetch_on_now(&live).await.unwrap_or_else(|_| ShelfRow::on_now_kept(guide, now));
                        if guards.borrow().is_current(HomeRowKind::OnNow, generation) {
                            page.dispatch(RowUpdate::Set(HomeRowKind::OnNow, row));
                        }
                    });
                }
            }
            move || drop(timer)
        });
    }
    {
        // Another device may have gone on with a title while this page was in the background.
        let sports: Rc<WebSportsService> = Rc::clone(&sports_service);
        let (service, live, gate, dispatcher, row_guards, sports_mirror) = (
            Rc::clone(&service),
            Rc::clone(&live_service),
            progress_gate.clone(),
            page.dispatcher(),
            row_guards.clone(),
            sports_mirror.clone(),
        );
        use_effect_with((), move |()| {
            let away_since = Cell::new(document_hidden().then(js_sys::Date::now));
            let document = web_sys::window().and_then(|window| window.document());
            let listener = document.map(|document| {
                EventListener::new(&document, "visibilitychange", move |_| {
                    let now = js_sys::Date::now();
                    if document_hidden() {
                        away_since.set(Some(now));
                        return;
                    }
                    let away_ms = away_since.take().map_or(0.0, |since| now - since);
                    if away_ms < REFRESH_AFTER_AWAY_MS || gate.is_forbidden() {
                        return;
                    }
                    let (service, live, gate, sports) =
                        (Rc::clone(&service), Rc::clone(&live), gate.clone(), Rc::clone(&sports));
                    let (page, guards) = (dispatcher.clone(), row_guards.clone());
                    let mut kinds = vec![HomeRowKind::ContinueWatching];
                    if *sports_mirror.borrow() {
                        kinds.push(HomeRowKind::LiveSports);
                    }
                    for kind in kinds {
                        let generation = guards.borrow_mut().begin(kind);
                        let (service, live, gate, sports, page, guards) = (
                            Rc::clone(&service),
                            Rc::clone(&live),
                            gate.clone(),
                            Rc::clone(&sports),
                            page.clone(),
                            guards.clone(),
                        );
                        spawn_local(async move {
                            // Positions saved just before hiding must reach the server first.
                            if kind == HomeRowKind::ContinueWatching {
                                gate.when_saves_done().await;
                            }
                            if !guards.borrow().is_current(kind, generation) {
                                return;
                            }
                            let fetched = fetch_row(&service, &live, &gate, &sports, kind).await;
                            if guards.borrow().is_current(kind, generation) {
                                page.dispatch(match fetched {
                                    Ok((row, _)) => RowUpdate::Set(kind, row),
                                    Err(_) => RowUpdate::NoAnswer(kind),
                                });
                            }
                        });
                    }
                })
            });
            move || drop(listener)
        });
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
        let sports = props.sports_available;
        Callback::from(move |()| {
            set_playing.set(None);
            on_load.emit(HomeRowKind::ContinueWatching);
            if sports {
                on_load.emit(HomeRowKind::LiveSports);
            }
        })
    };
    let on_play_again = {
        let set_playing = playing.setter();
        use_callback((), move |request: PlayRequest, ()| set_playing.set(Some(request)))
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
                        <Search min_length={1} regex={false} onsearch={Some(on_search.clone())} />
                    </div>
                    <div class="tp__web-player-home__scroll">
                        { content }
                    </div>
                </div>
            </div>
            if let Some(request) = &*playing {
                <WebPlayerWatching request={request.clone()} {on_back} on_play={on_play_again.clone()} />
            }
        </div>
    }
}
