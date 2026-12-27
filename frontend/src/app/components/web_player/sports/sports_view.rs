use super::{
    super::{
        favourites::{FinishOutcome, ToggleModel},
        titles::PlayRequest,
        WebPlayerWatching,
    },
    card::{league_chip_row, SportsCard, TeamOpen, TeamStar},
    model::{
        answer_today, channel_line, chip_leagues, effective_table_league, error_blocked_until, follow_up_league,
        group_events, is_two_sided, league_request_for_chip, playable_channels, refresh_due, rolled_selection,
        sports_days, table_leagues, ChannelLine, DayLoadGuard, SportsDay,
    },
    season_view::TeamSeasonView,
    standings_view::StandingsView,
};
use crate::{
    app::components::{CustomDialog, LoadingIndicator, NoContent, RadioButtonGroup, TextButton},
    hooks::use_service_context,
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{PlayerEventsRequest, SportsEventsAnswer, SportsLeague, TeamWriteError, WebSportsService},
};
use chrono::NaiveDate;
use gloo_events::EventListener;
use gloo_timers::callback::Interval;
use shared::model::{PlayerTeamDto, PlayerTeamRequest};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen::JsCast;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;
use yew::{platform::spawn_local, prelude::*};

/// Tick of the refresh timer while today is shown.
const REFRESH_INTERVAL_MS: u32 = 60_000;

fn now_ms() -> i64 { js_sys::Date::now() as i64 }

fn document_hidden() -> bool { web_sys::window().and_then(|window| window.document()).is_some_and(|doc| doc.hidden()) }

/// One weekday or day number of a chip, in the active language.
#[allow(clippy::cast_precision_loss)]
fn format_day_part(date: NaiveDate, locale: &str, weekday: bool) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let noon = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(
            date.and_hms_opt(12, 0, 0).unwrap_or_default(),
            chrono::Utc,
        )
        .timestamp();
        let millis = noon.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        let options = js_sys::Object::new();
        let (key, value) = if weekday { ("weekday", "short") } else { ("day", "numeric") };
        let _ = js_sys::Reflect::set(&options, &key.into(), &value.into());
        let _ = js_sys::Reflect::set(&options, &"timeZone".into(), &"UTC".into());
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_date_string(locale, &options).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        let raw = if weekday { date.format("%a").to_string() } else { date.format("%e").to_string() };
        raw.trim().to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoardStatus {
    Loading,
    Ready,
    Failed,
}

/// What the page shows: the newest applied answer, the chips of the last unfiltered answer
/// and the plugin's days.
#[derive(Clone, PartialEq)]
struct Board {
    status: BoardStatus,
    answer: Option<Rc<SportsEventsAnswer>>,
    answer_day_key: Option<String>,
    asked_league: Option<String>,
    chips: Rc<Vec<SportsLeague>>,
    days: Rc<Vec<SportsDay>>,
    loaded_at_ms: Option<i64>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            status: BoardStatus::Loading,
            answer: None,
            answer_day_key: None,
            asked_league: None,
            chips: Rc::default(),
            days: Rc::default(),
            loaded_at_ms: None,
        }
    }
}

enum BoardAction {
    Started,
    Booted {
        days: Rc<Vec<SportsDay>>,
    },
    Applied {
        answer: Rc<SportsEventsAnswer>,
        day_key: String,
        asked_league: Option<String>,
        loaded_at_ms: i64,
        today: Option<NaiveDate>,
    },
    Failed,
}

impl Reducible for Board {
    type Action = BoardAction;

    fn reduce(self: Rc<Self>, action: BoardAction) -> Rc<Self> {
        let mut next = (*self).clone();
        match action {
            BoardAction::Started => next.status = BoardStatus::Loading,
            BoardAction::Booted { days } => next.days = days,
            BoardAction::Applied { answer, day_key, asked_league, loaded_at_ms, today } => {
                next.chips = Rc::new(chip_leagues(asked_league.as_deref(), &answer, &next.chips));
                next.answer = Some(answer);
                next.answer_day_key = Some(day_key);
                next.asked_league = asked_league;
                next.loaded_at_ms = Some(loaded_at_ms);
                next.status = BoardStatus::Ready;
                // Every answer carries the plugin clock: a new plugin day rebuilds the chips.
                if let Some(today) = today {
                    let shown_today = next.days.iter().find(|day| day.offset == 0).map(|day| day.date);
                    if shown_today != Some(today) {
                        next.days = Rc::new(sports_days(today));
                    }
                }
            }
            BoardAction::Failed => next.status = BoardStatus::Failed,
        }
        Rc::new(next)
    }
}

/// The selection a timer or a visibility return refreshes from.
#[derive(Clone, Default)]
struct Selection {
    day: Option<SportsDay>,
    today: Option<NaiveDate>,
    league: Option<String>,
    asked_league: Option<String>,
    playing: bool,
}

#[derive(Clone)]
struct LoadContext {
    service: Rc<WebSportsService>,
    guard: Rc<RefCell<DayLoadGuard>>,
    alive: Rc<Cell<bool>>,
    blocked_until: Rc<Cell<i64>>,
    last_loaded: Rc<Cell<Option<i64>>>,
    selection: Rc<RefCell<Selection>>,
    dispatch: UseReducerDispatcher<Board>,
    set_day: UseStateSetter<Option<SportsDay>>,
}

impl LoadContext {
    fn is_current(&self, generation: u64, day_key: &str, asked: &Option<String>) -> bool {
        self.alive.get() && self.guard.borrow().is_current(generation, day_key, asked.as_deref())
    }

    /// Loads one day; a cut-short unfiltered answer asks once more for the league chosen by then.
    fn spawn_day(&self, day: SportsDay, first_asked: Option<String>) {
        let ctx = self.clone();
        ctx.dispatch.dispatch(BoardAction::Started);
        spawn_local(async move {
            let day_key = day.day_key();
            let mut asked = first_asked;
            loop {
                if !ctx.alive.get() {
                    return;
                }
                let generation = ctx.guard.borrow_mut().begin(&day_key, asked.as_deref());
                let request = match &asked {
                    Some(league) => PlayerEventsRequest::for_day_and_league(&day_key, league),
                    None => PlayerEventsRequest::for_day(&day_key),
                };
                match ctx.service.player_events(&request).await {
                    Ok(answer) => {
                        if !ctx.is_current(generation, &day_key, &asked) {
                            return;
                        }
                        let chosen = ctx.selection.borrow().league.clone();
                        if asked.is_some() && asked != chosen {
                            // Another league was chosen meanwhile and the shown answer already covers it.
                            return;
                        }
                        let truncated = answer.truncated;
                        let today = answer_today(&answer);
                        let loaded_at_ms = now_ms();
                        ctx.last_loaded.set(Some(loaded_at_ms));
                        ctx.dispatch.dispatch(BoardAction::Applied {
                            answer: Rc::new(answer),
                            day_key: day_key.clone(),
                            asked_league: asked.clone(),
                            loaded_at_ms,
                            today,
                        });
                        // After midnight the plugin day moved: today follows it, a
                        // hand-picked day keeps its date with its new offset.
                        if let Some(new_today) = today {
                            let sel = ctx.selection.borrow().clone();
                            if let (Some(previous), Some(selected)) = (sel.today, sel.day) {
                                if previous != new_today {
                                    let follows = selected.date == previous;
                                    let rolled = rolled_selection(selected, previous, new_today);
                                    ctx.set_day.set(Some(rolled));
                                    if follows {
                                        ctx.spawn_day(rolled, sel.asked_league.as_ref().and(sel.league.clone()));
                                        return;
                                    }
                                }
                            }
                        }
                        if let Some(league) = follow_up_league(asked.as_deref(), truncated, chosen.as_deref()) {
                            asked = Some(league);
                            continue;
                        }
                        return;
                    }
                    Err(error) => {
                        if ctx.is_current(generation, &day_key, &asked) {
                            ctx.blocked_until.set(error_blocked_until(now_ms(), &error));
                            ctx.dispatch.dispatch(BoardAction::Failed);
                        }
                        return;
                    }
                }
            }
        });
    }

    /// The timer and visibility-return refresh: only a visible, idle shown today, data at
    /// least one interval old and no running `429` wait.
    fn try_refresh(&self, selection: &Selection, visible: bool) {
        let shown_is_today = selection.day.zip(selection.today).is_some_and(|(day, today)| day.date == today);
        if refresh_due(
            now_ms(),
            self.last_loaded.get(),
            visible,
            selection.playing,
            shown_is_today,
            self.blocked_until.get(),
        ) {
            if let Some(day) = selection.day {
                self.spawn_day(day, selection.asked_league.as_ref().and(selection.league.clone()));
            }
        }
    }
}

fn play_title(event: &crate::services::SportsEvent) -> String {
    if is_two_sided(event) {
        let (home, away) = (
            event.home.as_ref().map(|team| team.name.as_str()).unwrap_or_default(),
            event.away.as_ref().map(|team| team.name.as_str()).unwrap_or_default(),
        );
        format!("{home} - {away}")
    } else {
        event.name.clone()
    }
}

fn play_request(event: &crate::services::SportsEvent, channel: &crate::services::SportsChannel) -> PlayRequest {
    PlayRequest::new(channel.virtual_id, play_title(event), None)
}

/// The newest star click per team key, so a queued write sends the last click with its league.
#[derive(Default)]
struct LatestStars {
    stars: HashMap<String, TeamStar>,
}

impl LatestStars {
    fn record(&mut self, star: &TeamStar) { self.stars.insert(star.id.clone(), star.clone()); }

    fn latest(&self, id: &str) -> Option<TeamStar> { self.stars.get(id).cloned() }

    fn forget(&mut self, id: &str) { self.stars.remove(id); }
}

struct TeamToggleContext {
    service: Rc<WebSportsService>,
    model: Rc<RefCell<ToggleModel<String>>>,
    latest: Rc<RefCell<LatestStars>>,
    alive: Rc<Cell<bool>>,
    toastr: Rc<crate::services::ToastrService>,
    translate: YewI18n,
    bump: Callback<()>,
}

/// Runs one team's writes to the end, queued ones included. Leaving the page stops
/// only the redraw and the toast, never the queued write itself.
fn run_team_request(ctx: TeamToggleContext, first_star: TeamStar, first_target: bool) {
    spawn_local(async move {
        let id = first_star.id.clone();
        let mut star = first_star;
        let mut target = first_target;
        loop {
            if let Some(newest) = ctx.latest.borrow().latest(&id) {
                star = newest;
            }
            let result = if target {
                let body = PlayerTeamRequest { name: star.name.clone(), league: star.league.clone() };
                ctx.service.add_team(&star.id, &body).await
            } else {
                ctx.service.remove_team(&star.id).await
            };
            match result {
                Ok(()) => {
                    let outcome = ctx.model.borrow_mut().finish_success(&id, target);
                    if ctx.alive.get() {
                        ctx.bump.emit(());
                    }
                    match outcome {
                        FinishOutcome::NextRequest(wish) => target = wish,
                        FinishOutcome::Settled { .. } => {
                            ctx.latest.borrow_mut().forget(&id);
                            return;
                        }
                    }
                }
                Err(error) => {
                    let outcome = ctx.model.borrow_mut().finish_error(&id);
                    ctx.latest.borrow_mut().forget(&id);
                    if ctx.alive.get() {
                        ctx.bump.emit(());
                        if outcome.show_toast {
                            let key = match error {
                                TeamWriteError::TooManyTeams => "MESSAGES.WEB_PLAYER.TOO_MANY_TEAMS",
                                TeamWriteError::Failed => "MESSAGES.WEB_PLAYER.FAVOURITE_UPDATE_FAILED",
                            };
                            ctx.toastr.error(ctx.translate.t(key));
                        }
                    }
                    return;
                }
            }
        }
    });
}

/// The first load: asked without dates, its plugin today starts the day chips and the shown day.
fn spawn_boot(ctx: LoadContext, set_day: UseStateSetter<Option<SportsDay>>) {
    ctx.dispatch.dispatch(BoardAction::Started);
    spawn_local(async move {
        // Only the day matters here, the events come with the load of that day.
        let request = PlayerEventsRequest { limit: Some(1), ..PlayerEventsRequest::default() };
        match ctx.service.player_events(&request).await {
            Ok(answer) => {
                if !ctx.alive.get() {
                    return;
                }
                match answer_today(&answer) {
                    Some(today) => {
                        let days = sports_days(today);
                        let today_day = days.iter().find(|day| day.offset == 0).copied();
                        ctx.dispatch.dispatch(BoardAction::Booted { days: Rc::new(days) });
                        if let Some(day) = today_day {
                            set_day.set(Some(day));
                            ctx.spawn_day(day, None);
                        }
                    }
                    None => ctx.dispatch.dispatch(BoardAction::Failed),
                }
            }
            Err(error) => {
                if ctx.alive.get() {
                    ctx.blocked_until.set(error_blocked_until(now_ms(), &error));
                    ctx.dispatch.dispatch(BoardAction::Failed);
                }
            }
        }
    });
}

/// Which of the two page views is shown: the day games, or the league tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SportsTab {
    Games,
    Tables,
}

#[derive(Properties, Clone, PartialEq)]
pub struct WebPlayerSportsProps {
    /// Whether the capabilities list the standings method; without it the page has no switch.
    #[prop_or_default]
    pub standings_available: bool,
    /// Whether the capabilities list the team season method; without it team names stay text.
    #[prop_or_default]
    pub season_available: bool,
}

/// Sports page of the web player: league chips, the plugin's days, then the events of the
/// shown day in Live, Later and Finished groups. Playback covers the page like on home.
/// With the standings method listed, a switch offers the league tables instead, and a team
/// name opens the season of that team inside the page.
#[component]
pub fn WebPlayerSports(props: &WebPlayerSportsProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let services = use_service_context();
    let service = use_memo((), |()| Rc::new(WebSportsService::new()));
    let board = use_reducer(Board::default);
    let selected_day = use_state(|| None::<SportsDay>);
    let selected_league = use_state(|| None::<String>);
    let view_tab = use_state(|| SportsTab::Games);
    let season_open = use_state(|| None::<TeamOpen>);
    let scroll_ref = use_node_ref();
    let saved_scroll_top = use_mut_ref(|| 0);
    let saved_focus_key = use_mut_ref(|| None::<String>);
    let was_season_open = use_mut_ref(|| false);
    let playing = use_state(|| None::<PlayRequest>);
    let choose_event = use_state(|| None::<Rc<crate::services::SportsEvent>>);
    let team_model = use_mut_ref(ToggleModel::<String>::new);
    let latest_stars = use_mut_ref(LatestStars::default);
    let team_rev = use_state(|| 0u64);
    let teams_requested = use_memo((), |()| Rc::new(Cell::new(false)));
    let document_visible = use_state(|| !document_hidden());
    let selection = use_mut_ref(Selection::default);
    let memo_service: Rc<WebSportsService> = Rc::clone(&service);
    let memo_dispatch = board.dispatcher();
    let memo_selection = selection.clone();
    let memo_set_day = selected_day.setter();
    let load_ctx = use_memo((), move |()| LoadContext {
        service: memo_service,
        guard: Rc::new(RefCell::new(DayLoadGuard::default())),
        alive: Rc::new(Cell::new(true)),
        blocked_until: Rc::new(Cell::new(0)),
        last_loaded: Rc::new(Cell::new(None)),
        selection: memo_selection,
        dispatch: memo_dispatch,
        set_day: memo_set_day,
    });

    {
        // Loading the page ends every answer and timer with it.
        let ctx = (*load_ctx).clone();
        use_effect_with((), move |()| {
            ctx.alive.set(true);
            move || {
                ctx.alive.set(false);
                ctx.guard.borrow_mut().invalidate();
            }
        });
    }
    {
        let ctx = (*load_ctx).clone();
        let set_day = selected_day.setter();
        use_effect_with((), move |()| {
            spawn_boot(ctx, set_day);
            || ()
        });
    }
    {
        // Favourite teams load once. After a failure every later day answer tries again, and
        // clicks made until then win over the list.
        let service_clone: Rc<WebSportsService> = Rc::clone(&service);
        let (service, alive, bump) = (service_clone, load_ctx.alive.clone(), team_rev.clone());
        let (model, requested) = (team_model.clone(), teams_requested.clone());
        use_effect_with(board.loaded_at_ms, move |_| {
            if requested.replace(true) {
                return;
            }
            spawn_local(async move {
                let teams: Vec<PlayerTeamDto> = if let Ok(teams) = service.list_teams().await {
                    teams.unwrap_or_default()
                } else {
                    requested.set(false);
                    return;
                };
                if !alive.get() {
                    return;
                }
                {
                    let mut model = model.borrow_mut();
                    model.apply_server_keys(teams.into_iter().map(|team| team.id));
                    model.finish_initial_load();
                }
                bump.set(bump.wrapping_add(1));
            });
        });
    }
    {
        // Coming back refreshes when the shown data is older than the interval.
        let (ctx, mirror, set_visible) = ((*load_ctx).clone(), selection.clone(), document_visible.setter());
        use_effect_with((), move |()| {
            let document = web_sys::window().and_then(|window| window.document());
            let listener = document.map(|document| {
                let (ctx, mirror, set_visible) = (ctx.clone(), mirror.clone(), set_visible.clone());
                EventListener::new(&document, "visibilitychange", move |_| {
                    let visible = !document_hidden();
                    set_visible.set(visible);
                    if visible {
                        let current = mirror.borrow().clone();
                        ctx.try_refresh(&current, true);
                    }
                })
            });
            move || drop(listener)
        });
    }

    let board_snapshot = (*board).clone();
    let playing_now = playing.is_some();
    let shown_today = board_snapshot.days.iter().find(|day| day.offset == 0).map(|day| day.date);
    let shown_is_today = (*selected_day).zip(shown_today).is_some_and(|(day, today)| day.date == today);
    *selection.borrow_mut() = Selection {
        day: *selected_day,
        today: shown_today,
        league: (*selected_league).clone(),
        asked_league: board_snapshot.asked_league.clone(),
        playing: playing_now,
    };
    {
        // A minute timer only while the document is visible, nothing plays and today is shown.
        let (ctx, mirror) = ((*load_ctx).clone(), selection.clone());
        let timer_on = *document_visible && !playing_now && shown_is_today;
        use_effect_with(timer_on, move |&on| {
            let timer = on.then(|| {
                let (ctx, mirror) = (ctx.clone(), mirror.clone());
                Interval::new(REFRESH_INTERVAL_MS, move || {
                    let current = mirror.borrow().clone();
                    ctx.try_refresh(&current, !document_hidden());
                })
            });
            move || drop(timer)
        });
    }

    let load_ctx_cloned = (*load_ctx).clone();
    let on_day_click = {
        let set_day = selected_day.setter();
        let ctx = load_ctx_cloned.clone();
        Callback::from(move |day: SportsDay| {
            set_day.set(Some(day));
            ctx.spawn_day(day, None);
        })
    };
    let on_league_click = {
        let set_league = selected_league.setter();
        let ctx = load_ctx_cloned.clone();
        let day = *selected_day;
        let asked = board_snapshot.asked_league.clone();
        let truncated = board_snapshot.answer.as_ref().is_some_and(|answer| answer.truncated);
        Callback::from(move |code: Option<String>| {
            let target = league_request_for_chip(code.as_deref(), asked.as_deref(), truncated);
            let reload = target.is_some() || (code.is_none() && asked.is_some());
            ctx.selection.borrow_mut().league.clone_from(&code);
            set_league.set(code);
            if reload {
                if let Some(day) = day {
                    ctx.spawn_day(day, target);
                }
            }
        })
    };
    let on_retry = {
        let ctx = load_ctx_cloned.clone();
        let set_day = selected_day.setter();
        let day = *selected_day;
        Callback::from(move |()| match day {
            Some(day) => ctx.spawn_day(day, None),
            None => spawn_boot(ctx.clone(), set_day.clone()),
        })
    };
    let on_activate_card = {
        let set_playing = playing.setter();
        let set_choose = choose_event.setter();
        Callback::from(move |event: crate::services::SportsEvent| match channel_line(&event) {
            ChannelLine::One(channel) => set_playing.set(Some(play_request(&event, channel))),
            ChannelLine::Many(_) => set_choose.set(Some(Rc::new(event))),
            ChannelLine::None => {}
        })
    };
    let on_toggle_team = {
        let (service, model, alive, latest) =
            (load_ctx_cloned.service.clone(), team_model.clone(), load_ctx_cloned.alive.clone(), latest_stars.clone());
        let toastr = Rc::clone(&services.toastr);
        let translate = translate.clone();
        let rev = team_rev.clone();
        Callback::from(move |star: TeamStar| {
            latest.borrow_mut().record(&star);
            let start = model.borrow_mut().toggle(&star.id);
            rev.set(rev.wrapping_add(1));
            if let Some(target) = start {
                run_team_request(
                    TeamToggleContext {
                        service: service.clone(),
                        model: model.clone(),
                        latest: latest.clone(),
                        alive: alive.clone(),
                        toastr: toastr.clone(),
                        translate: translate.clone(),
                        bump: Callback::from({
                            let rev = rev.clone();
                            move |()| rev.set(rev.wrapping_add(1))
                        }),
                    },
                    star,
                    target,
                );
            }
        })
    };
    let on_open_team = {
        let set_season = season_open.setter();
        let scroll = scroll_ref.clone();
        let saved_top = saved_scroll_top.clone();
        let saved_key = saved_focus_key.clone();
        Callback::from(move |team: TeamOpen| {
            if let Some(box_el) = scroll.cast::<web_sys::HtmlElement>() {
                *saved_top.borrow_mut() = box_el.scroll_top();
            }
            *saved_key.borrow_mut() = Some(team.id.clone());
            set_season.set(Some(team));
        })
    };
    let on_season_back = {
        let set_season = season_open.setter();
        Callback::from(move |()| set_season.set(None))
    };
    {
        // Closing the season puts the page back where it was: scroll place and focus.
        let (scroll, saved_top, saved_key, was_open) =
            (scroll_ref.clone(), saved_scroll_top.clone(), saved_focus_key.clone(), was_season_open.clone());
        use_effect_with(season_open.is_some(), move |&is_open| {
            let was_open_before = *was_open.borrow();
            *was_open.borrow_mut() = is_open;
            if was_open_before && !is_open {
                if let Some(box_el) = scroll.cast::<web_sys::HtmlElement>() {
                    box_el.set_scroll_top(*saved_top.borrow());
                    if let Some(key) = saved_key.borrow().clone() {
                        let selector = format!("[data-season-open-key=\"{key}\"]");
                        // The games and the tables stay mounted side by side, one of them hidden:
                        // only a button in the shown view may take the focus back.
                        if let Ok(matches) = box_el.query_selector_all(&selector) {
                            for index in 0..matches.length() {
                                let Some(wrap) =
                                    matches.get(index).and_then(|node| node.dyn_into::<web_sys::Element>().ok())
                                else {
                                    continue;
                                };
                                let Ok(Some(button)) = wrap.query_selector("button") else {
                                    continue;
                                };
                                if button.closest("[hidden]").ok().flatten().is_some() {
                                    continue;
                                }
                                if let Ok(button) = button.dyn_into::<web_sys::HtmlElement>() {
                                    let _ = button.focus();
                                }
                                break;
                            }
                        }
                    }
                }
            }
            || ()
        });
    }
    let on_tab_change = {
        let set_tab = view_tab.setter();
        Callback::from(move |tables: bool| set_tab.set(if tables { SportsTab::Tables } else { SportsTab::Games }))
    };
    let on_tables_league = {
        let set_league = selected_league.setter();
        Callback::from(move |code: Option<String>| {
            if let Some(code) = code {
                set_league.set(Some(code));
            }
        })
    };
    let on_back = {
        let set_playing = playing.setter();
        Callback::from(move |()| set_playing.set(None))
    };
    let on_play_again = {
        let set_playing = playing.setter();
        Callback::from(move |request: PlayRequest| set_playing.set(Some(request)))
    };
    let on_close_choose = {
        let set_choose = choose_event.setter();
        Callback::from(move |()| set_choose.set(None))
    };

    let _team_rev = *team_rev;
    let favourite_ids: HashSet<String> = team_model.borrow().displayed_keys().cloned().collect();
    let league_labels: std::collections::HashMap<String, String> =
        board_snapshot.chips.iter().map(|league| (league.code.clone(), league.short_label().to_string())).collect();
    let team_data_codes: HashSet<String> =
        board_snapshot.chips.iter().filter(|league| league.team_data).map(|league| league.code.clone()).collect();
    let selected_key = (*selected_day).map(|day| day.day_key());
    let shown_answer = board_snapshot
        .answer
        .as_ref()
        .filter(|_| board_snapshot.answer_day_key.is_some() && board_snapshot.answer_day_key == selected_key)
        .filter(|_| board_snapshot.asked_league.is_none() || board_snapshot.asked_league == *selected_league);
    let groups = shown_answer
        .map(|answer| group_events(&answer.events, selected_league.as_deref(), &favourite_ids))
        .unwrap_or_default();

    let season_open_team = props.season_available.then_some(on_open_team.clone());

    let content = if board_snapshot.status == BoardStatus::Failed && shown_answer.is_none() {
        html! {
            <NoContent
                icon="Error"
                text={translate.t("LABEL.WEB_PLAYER_SPORTS_LOAD_FAILED")}
                action_label={translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={Some(on_retry.clone())}
            />
        }
    } else if shown_answer.is_none() {
        html! {
            <div class="tp__web-player-sports__status">
                <LoadingIndicator loading={true} />
            </div>
        }
    } else if board_snapshot.chips.is_empty() {
        html! { <NoContent icon="Throphy" text={translate.t("LABEL.WEB_PLAYER_SPORTS_NO_LEAGUES")} /> }
    } else if groups.is_empty() {
        html! { <NoContent icon="Calendar" text={translate.t("LABEL.WEB_PLAYER_SPORTS_EMPTY_DAY")} /> }
    } else {
        html! {
            <>
                { for groups.into_iter().map(|slot| {
                    let title = translate.t(slot.group.title_key());
                    html! {
                        <section class="tp__web-player-sports__group">
                            <h2 class="tp__web-player-sports__group-title">
                                { title }
                                <span class="tp__web-player-sports__group-count">{ slot.events.len().to_string() }</span>
                            </h2>
                            <div class="tp__web-player-sports__cards">
                                { for slot.events.into_iter().map(|event| {
                                    let league_label = league_labels
                                        .get(&event.league)
                                        .cloned()
                                        .unwrap_or_else(|| event.league.clone());
                                    let is_favourite = |team: &Option<crate::services::SportsTeam>| {
                                        team.as_ref().and_then(|team| team.id.as_deref()).is_some_and(|id| favourite_ids.contains(id))
                                    };
                                    let event_id = event.id.clone();
                                    let event_open_team =
                                        season_open_team.clone().filter(|_| team_data_codes.contains(&event.league));
                                    html! {
                                        <SportsCard
                                            key={event_id}
                                            home_favourite={is_favourite(&event.home)}
                                            away_favourite={is_favourite(&event.away)}
                                            {league_label}
                                            locale={locale.code.clone()}
                                            on_activate={on_activate_card.clone()}
                                            on_toggle_team={on_toggle_team.clone()}
                                            on_open_team={event_open_team}
                                            {event}
                                        />
                                    }
                                }) }
                            </div>
                        </section>
                    }
                }) }
            </>
        }
    };

    let in_season = season_open.is_some();
    let effective_league = effective_table_league(selected_league.as_deref(), &board_snapshot.chips);
    let table_chips = table_leagues(&board_snapshot.chips);
    let league_chips = if in_season {
        Html::default()
    } else if *view_tab == SportsTab::Tables {
        league_chip_row(&translate, &table_chips, effective_league.as_deref(), false, &on_tables_league)
    } else {
        league_chip_row(&translate, &board_snapshot.chips, selected_league.as_deref(), true, &on_league_click)
    };

    let view_switch = if props.standings_available && effective_league.is_some() && !in_season {
        let selected = Rc::new(vec![if *view_tab == SportsTab::Tables { "tables" } else { "games" }.to_string()]);
        let on_select = {
            let change = on_tab_change.clone();
            Callback::from(move |chosen: Rc<Vec<String>>| change.emit(chosen.iter().any(|value| value == "tables")))
        };
        html! {
            <div class="tp__web-player-sports__view-switch">
                <RadioButtonGroup
                    options={Rc::new(vec!["games".to_string(), "tables".to_string()])}
                    labels={Some(Rc::new(vec![
                        translate.t("LABEL.WEB_PLAYER_SPORTS_GAMES"),
                        translate.t("LABEL.WEB_PLAYER_SPORTS_TABLES"),
                    ]))}
                    {selected}
                    multi_select={false}
                    none_allowed={false}
                    on_select={on_select}
                />
            </div>
        }
    } else {
        Html::default()
    };

    let season_view = match &*season_open {
        Some(open) => {
            let favourite = favourite_ids.contains(&open.id);
            html! {
                <TeamSeasonView
                    team_id={open.id.clone()}
                    team_name={open.name.clone()}
                    league={open.league.clone()}
                    {favourite}
                    locale={locale.code.clone()}
                    service={(*service).clone()}
                    scroll_container={scroll_ref.clone()}
                    on_toggle_team={on_toggle_team.clone()}
                    on_back={on_season_back.clone()}
                />
            }
        }
        None => Html::default(),
    };

    let standings_block = if props.standings_available && effective_league.is_some() {
        html! {
            <StandingsView
                active={!in_season && *view_tab == SportsTab::Tables}
                effective_league={effective_league.clone()}
                visible={*document_visible}
                locale={locale.code.clone()}
                favourite_ids={Rc::new(favourite_ids.clone())}
                service={(*service).clone()}
                on_toggle_team={on_toggle_team.clone()}
                on_open_team={season_open_team.clone()}
            />
        }
    } else {
        Html::default()
    };

    let day_chips = if board_snapshot.days.is_empty() {
        Html::default()
    } else {
        html! {
            <div class="tp__web-player-sports__days" role="group" aria-label={translate.t("LABEL.WEB_PLAYER_SPORTS_DAY")}>
                { for board_snapshot.days.iter().map(|day| {
                    let day = *day;
                    let selected = *selected_day == Some(day);
                    let weekday = format_day_part(day.date, &locale.code, true);
                    let day_number = format_day_part(day.date, &locale.code, false);
                    let name = match day.relative_label_key() {
                        Some(key) => translate.t(key),
                        None => weekday.clone(),
                    };
                    let aria_label = format!("{name} {weekday} {day_number}");
                    let on_click = on_day_click.clone();
                    html! {
                        <button
                            type="button"
                            key={day.day_key()}
                            class={classes!("tp__web-player-sports__day-chip", selected.then_some("tp__web-player-sports__day-chip--active"))}
                            aria-pressed={selected.to_string()}
                            aria-label={aria_label}
                            onclick={Callback::from(move |_: MouseEvent| on_click.emit(day))}
                        >
                            <span class="tp__web-player-sports__day-name">{ name }</span>
                            <span class="tp__web-player-sports__day-number">{ day_number }</span>
                        </button>
                    }
                }) }
            </div>
        }
    };

    let dialog = match &*choose_event {
        Some(event) => {
            let channels = playable_channels(event).into_iter().cloned().collect::<Vec<_>>();
            let on_close = on_close_choose.clone();
            let set_choose = choose_event.setter();
            let set_playing = playing.setter();
            html! {
                <CustomDialog
                    class="tp__content-dialog"
                    open={true}
                    modal={true}
                    close_on_backdrop_click={true}
                    on_close={Some(on_close.clone())}
                    aria_label={Some(translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL"))}
                >
                    <h2>{ translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL") }</h2>
                    <div class="tp__web-player-sports__channel-choice">
                        { for channels.into_iter().map(|channel| {
                            let request = play_request(event, &channel);
                            let (set_playing, set_choose) = (set_playing.clone(), set_choose.clone());
                            let onclick = Callback::from(move |_: String| {
                                set_choose.set(None);
                                set_playing.set(Some(request.clone()));
                            });
                            html! {
                                <TextButton
                                    name={format!("channel-{}", channel.virtual_id)}
                                    icon="Live"
                                    title={channel.name.clone()}
                                    class="tp__web-player-sports__channel-option"
                                    {onclick}
                                />
                            }
                        }) }
                    </div>
                    <div class="tp__dialog__toolbar">
                        <div class="tp__dialog__toolbar-left">
                            <TextButton name="cancel-channel-choice" title={translate.t("LABEL.CANCEL")} onclick={Callback::from(move |_: String| on_close.emit(()))} />
                        </div>
                        <div class="tp__dialog__toolbar-right"></div>
                    </div>
                </CustomDialog>
            }
        }
        None => Html::default(),
    };

    let show_days = !in_season && *view_tab == SportsTab::Games;
    html! {
        <div class="tp__web-player-page">
            <div class="tp__web-player-page__catalog" hidden={playing.is_some()}>
                <div class="tp__web-player-sports">
                    { view_switch }
                    { league_chips }
                    if show_days {
                        { day_chips }
                    }
                    <div class="tp__web-player-sports__scroll" ref={scroll_ref.clone()}>
                        // The lists stay mounted under an open season: their data and the focus target survive it.
                        <div hidden={in_season || *view_tab == SportsTab::Tables}>
                            { content }
                        </div>
                        if props.standings_available {
                            <div hidden={in_season || *view_tab == SportsTab::Games}>
                                { standings_block }
                            </div>
                        }
                        if in_season {
                            { season_view }
                        }
                    </div>
                </div>
                { dialog }
            </div>
            if let Some(request) = &*playing {
                <WebPlayerWatching request={request.clone()} {on_back} on_play={on_play_again.clone()} />
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::LatestStars;
    use crate::app::components::web_player::sports::card::TeamStar;

    fn star(league: &str) -> TeamStar {
        TeamStar { id: "espn:football:8".to_string(), name: "Detroit Lions".to_string(), league: league.to_string() }
    }

    #[test]
    fn the_last_star_click_wins_with_its_league() {
        let mut stars = LatestStars::default();
        stars.record(&star("nfl"));
        assert_eq!(stars.latest("espn:football:8").map(|star| star.league), Some("nfl".to_string()));
        stars.record(&star("nfc")); // the same club, clicked on a card of another league
        assert_eq!(stars.latest("espn:football:8").map(|star| star.league), Some("nfc".to_string()));
        assert_eq!(stars.latest("espn:football:9"), None);
        stars.forget("espn:football:8");
        assert_eq!(stars.latest("espn:football:8"), None);
    }
}
