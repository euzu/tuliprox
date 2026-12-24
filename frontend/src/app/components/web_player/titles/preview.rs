use super::{
    backdrop::BackdropStage,
    model::{
        choose_backdrop, format_rating, BackdropFinishOutcome, BackdropImage, BackdropRequestState,
        BackdropSelectOutcome, CachedTitleDetails, HOVER_BACKDROP_DELAY_MS,
    },
};
use crate::{
    app::components::AppIcon,
    i18n::{use_translation, YewI18n},
    services::{TitleKind, WebCatalogService},
};
use gloo_timers::callback::Timeout;
use shared::model::CatalogTitleDto;
use std::{cell::RefCell, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// Preview and backdrop update sent from the grid or details view without re-rendering the grid.
#[derive(Clone)]
pub enum TitlePreviewEvent {
    HoverStart(Rc<CatalogTitleDto>),
    HoverEnd,
    Focus(Rc<CatalogTitleDto>),
    FirstPage(Option<Rc<CatalogTitleDto>>),
    OpenDetail(Rc<CatalogTitleDto>),
    Reset,
    DetailBackdrop(Option<BackdropImage>),
    DetailCache(TitleKind, u32, CachedTitleDetails),
}

/// Stable pointer-compared handle routing grid hover/focus events to `TitlePreviewStage`.
#[derive(Clone, Default)]
pub struct TitlePreviewHandle {
    listener: Rc<RefCell<Option<Callback<TitlePreviewEvent>>>>,
}

impl PartialEq for TitlePreviewHandle {
    fn eq(&self, other: &Self) -> bool { Rc::ptr_eq(&self.listener, &other.listener) }
}

impl TitlePreviewHandle {
    pub fn new() -> Self { Self::default() }

    pub fn set_listener(&self, listener: Option<Callback<TitlePreviewEvent>>) {
        *self.listener.borrow_mut() = listener;
    }

    pub fn emit(&self, event: TitlePreviewEvent) {
        // Clone and drop the RefCell borrow before invoking so listeners may re-enter safely.
        let listener = self.listener.borrow().clone();
        if let Some(cb) = listener {
            cb.emit(event);
        }
    }
}

#[derive(Clone)]
struct BackdropTargets {
    service: Rc<WebCatalogService>,
    state: Rc<RefCell<BackdropRequestState>>,
    active_backdrop: UseStateHandle<Option<BackdropImage>>,
    current_genre: UseStateHandle<Option<String>>,
}

#[derive(Clone)]
struct PreviewDispatcher {
    targets: BackdropTargets,
    current_title: UseStateHandle<Option<Rc<CatalogTitleDto>>>,
    hover_timer: Rc<RefCell<Option<Timeout>>>,
    current_id_ref: Rc<RefCell<Option<u32>>>,
}

impl PreviewDispatcher {
    fn cancel_timer(&self) { *self.hover_timer.borrow_mut() = None; }

    fn set_active_title(&self, title: Option<Rc<CatalogTitleDto>>, genre: Option<String>) {
        *self.current_id_ref.borrow_mut() = title.as_ref().map(|entry| entry.virtual_id);
        self.current_title.set(title);
        self.targets.current_genre.set(genre);
    }

    fn handle(&self, kind: TitleKind, event: TitlePreviewEvent) {
        match event {
            TitlePreviewEvent::HoverStart(item) => {
                self.cancel_timer();
                let genre = self.targets.state.borrow_mut().peek_genre(kind, item.virtual_id);
                self.set_active_title(Some(Rc::clone(&item)), genre);
                let targets = self.targets.clone();
                let timer = Timeout::new(HOVER_BACKDROP_DELAY_MS, move || {
                    select_backdrop_title(&targets, kind, &item);
                });
                *self.hover_timer.borrow_mut() = Some(timer);
            }
            TitlePreviewEvent::HoverEnd => self.cancel_timer(),
            TitlePreviewEvent::Focus(item) => {
                self.cancel_timer();
                let genre = self.targets.state.borrow_mut().peek_genre(kind, item.virtual_id);
                self.set_active_title(Some(Rc::clone(&item)), genre);
                select_backdrop_title(&self.targets, kind, &item);
            }
            TitlePreviewEvent::FirstPage(first) => {
                self.cancel_timer();
                *self.current_id_ref.borrow_mut() = first.as_ref().map(|entry| entry.virtual_id);
                self.current_title.set(first.clone());
                if let Some(title) = first {
                    select_backdrop_title(&self.targets, kind, &title);
                } else {
                    self.targets.active_backdrop.set(None);
                    self.targets.current_genre.set(None);
                }
            }
            TitlePreviewEvent::OpenDetail(item) => {
                self.cancel_timer();
                self.targets.state.borrow_mut().clear_wanted();
                let same_title = *self.current_id_ref.borrow() == Some(item.virtual_id);
                *self.current_id_ref.borrow_mut() = Some(item.virtual_id);
                self.current_title.set(Some(item));
                if !same_title {
                    self.targets.active_backdrop.set(None);
                    self.targets.current_genre.set(None);
                }
            }
            TitlePreviewEvent::Reset => {
                self.cancel_timer();
                self.targets.state.borrow_mut().clear_wanted();
                self.set_active_title(None, None);
                self.targets.active_backdrop.set(None);
            }
            TitlePreviewEvent::DetailBackdrop(image) => self.targets.active_backdrop.set(image),
            TitlePreviewEvent::DetailCache(detail_kind, virtual_id, details) => {
                self.targets.current_genre.set(details.genre.clone());
                self.targets.state.borrow_mut().cache_details(detail_kind, virtual_id, details);
            }
        }
    }
}

fn start_backdrop_fetch(targets: BackdropTargets, seq: u64, kind: TitleKind, virtual_id: u32) {
    spawn_local(async move {
        let details = match kind {
            TitleKind::Movies => targets
                .service
                .get_movie_details(virtual_id, false)
                .await
                .ok()
                .flatten()
                .map(|dto| CachedTitleDetails::from_dto(&dto, None)),
            TitleKind::Series => targets
                .service
                .get_series_details(virtual_id, false)
                .await
                .ok()
                .flatten()
                .map(|dto| CachedTitleDetails::from_dto(&dto.details, None)),
        };

        let finish = targets.state.borrow_mut().finish(seq, kind, virtual_id, details);
        match finish {
            BackdropFinishOutcome::Applied(resolved) => {
                targets.active_backdrop.set(resolved.backdrop);
                targets.current_genre.set(resolved.genre);
            }
            BackdropFinishOutcome::DroppedStartNext { seq: next_seq, kind: next_kind, virtual_id: next_id } => {
                start_backdrop_fetch(targets, next_seq, next_kind, next_id);
            }
            BackdropFinishOutcome::Dropped => {}
        }
    });
}

fn select_backdrop_title(targets: &BackdropTargets, kind: TitleKind, title: &CatalogTitleDto) {
    match targets.state.borrow_mut().select(kind, title.virtual_id, title.poster.clone()) {
        BackdropSelectOutcome::Cached(details) => {
            targets.active_backdrop.set(details.backdrop);
            targets.current_genre.set(details.genre);
        }
        BackdropSelectOutcome::Fetch { seq, kind, virtual_id } => {
            start_backdrop_fetch(targets.clone(), seq, kind, virtual_id);
        }
        BackdropSelectOutcome::Queued => {}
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
pub struct TitlePreviewStageProps {
    pub kind: TitleKind,
    pub handle: TitlePreviewHandle,
    #[prop_or_default]
    pub detail_mode: bool,
    #[prop_or_default]
    pub detail_poster: Option<String>,
    #[prop_or_default]
    pub sidebar: Html,
    #[prop_or_default]
    pub children: Children,
}

/// Owns hover/focus preview state and renders the backdrop stage and facts header without re-rendering the grid.
#[component]
pub fn TitlePreviewStage(props: &TitlePreviewStageProps) -> Html {
    let translate = use_translation();
    let catalog_service = use_memo((), |()| Rc::new(WebCatalogService::new()));
    let backdrop_state = use_mut_ref(BackdropRequestState::default);
    let current_title = use_state(|| None::<Rc<CatalogTitleDto>>);
    let active_backdrop = use_state(|| None::<BackdropImage>);
    let current_genre = use_state(|| None::<String>);
    let hover_timer = use_mut_ref(|| None::<Timeout>);
    let current_id_ref = use_mut_ref(|| None::<u32>);
    let kind_ref = use_mut_ref(|| props.kind);
    *kind_ref.borrow_mut() = props.kind;

    let dispatcher = PreviewDispatcher {
        targets: BackdropTargets {
            service: Rc::clone(&catalog_service),
            state: backdrop_state,
            active_backdrop: active_backdrop.clone(),
            current_genre: current_genre.clone(),
        },
        current_title: current_title.clone(),
        hover_timer,
        current_id_ref,
    };

    {
        let handle = props.handle.clone();
        use_effect_with(handle, move |handle| {
            let listener = Callback::from(move |event: TitlePreviewEvent| {
                let kind = *kind_ref.borrow();
                dispatcher.handle(kind, event);
            });
            handle.set_listener(Some(listener));
            let cleanup_handle = handle.clone();
            move || cleanup_handle.set_listener(None)
        });
    }

    let fallback_poster =
        props.detail_poster.clone().or_else(|| (*current_title).as_ref().and_then(|title| title.poster.clone()));
    let backdrop_for_stage = (*active_backdrop)
        .clone()
        .or_else(|| (*current_title).as_ref().and_then(|title| choose_backdrop(&[], title.poster.as_deref())));

    html! {
        <div class="tp__web-titles">
            <BackdropStage image={backdrop_for_stage} {fallback_poster} detail_mode={props.detail_mode} />
            <div class="tp__web-titles__foreground">
                if props.detail_mode {
                    { props.children.clone() }
                } else {
                    <div class="tp__web-titles__layout">
                        { props.sidebar.clone() }
                        <div class="tp__web-titles__main">
                            { render_facts_header(
                                &translate,
                                props.kind,
                                (*current_title).as_deref(),
                                (*current_genre).as_deref(),
                            ) }
                            { props.children.clone() }
                        </div>
                    </div>
                }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn preview_handle_compares_by_pointer_identity() {
        let first = TitlePreviewHandle::new();
        let cloned = first.clone();
        let second = TitlePreviewHandle::new();

        assert!(first == cloned);
        assert!(first != second);
    }

    #[test]
    fn preview_handle_delivers_events_and_allows_reentrant_listener_updates() {
        let handle = TitlePreviewHandle::new();
        // Emitting without a listener is a safe no-op.
        handle.emit(TitlePreviewEvent::HoverEnd);

        let hits = Rc::new(Cell::new(0usize));
        let hits_clone = Rc::clone(&hits);
        let inner_handle = handle.clone();
        handle.set_listener(Some(Callback::from(move |event| {
            if matches!(event, TitlePreviewEvent::Reset) {
                hits_clone.set(hits_clone.get() + 1);
                inner_handle.set_listener(None);
            }
        })));

        handle.emit(TitlePreviewEvent::Reset);
        handle.emit(TitlePreviewEvent::Reset);
        assert_eq!(hits.get(), 1);
    }
}
