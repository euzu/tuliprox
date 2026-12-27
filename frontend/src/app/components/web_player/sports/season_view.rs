use super::{
    super::guide_panel::{format_date_time, format_month},
    card::{favourite_star, TeamLogo, TeamStar},
    model::{blocked_until, status_kind},
    season_model::{
        group_season_games, next_game_index, opponent_of, own_score_text, retry_allowed, team_result, SeasonSide,
        TeamResult,
    },
    standings_model::LoadGuard,
};
use crate::{
    app::components::{LoadingIndicator, NoContent, TextButton},
    hooks::use_key_down,
    i18n::{use_translation, YewI18n},
    services::{PlayerCallError, SportsEvent, TeamSeasonAnswer, WebSportsService, RATE_LIMIT_DEFAULT_WAIT_SECS},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;
use yew::{platform::spawn_local, prelude::*};

/// The month of one start time in the browser time zone, for the month groups.
#[allow(clippy::cast_precision_loss)]
fn local_month(ts: i64) -> (i32, u32) {
    #[cfg(target_arch = "wasm32")]
    {
        let date = js_sys::Date::new(&JsValue::from_f64(ts.saturating_mul(1000) as f64));
        (i32::try_from(date.get_full_year()).unwrap_or(0), date.get_month() + 1)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use chrono::TimeZone;
        chrono::Local
            .timestamp_opt(ts, 0)
            .single()
            .map_or((0, 0), |time| (chrono::Datelike::year(&time), chrono::Datelike::month(&time)))
    }
}

/// The page clock in milliseconds, for the limited-retry wait.
fn now_ms() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        chrono::Utc::now().timestamp_millis()
    }
}

#[derive(Clone, PartialEq)]
enum SeasonUi {
    Loading,
    Ready(Rc<TeamSeasonAnswer>),
    Unsupported,
    /// Too many requests, by a busy answer or a `429`: retry only after `until_ms`.
    Limited {
        until_ms: i64,
    },
    Failed,
}

#[derive(Properties, Clone, PartialEq)]
pub struct TeamSeasonViewProps {
    pub team_id: String,
    pub team_name: String,
    pub league: String,
    pub favourite: bool,
    /// Active locale for dates and months.
    pub locale: String,
    pub service: Rc<WebSportsService>,
    /// The scroll box of the sports page; the next game scrolls inside it only.
    pub scroll_container: NodeRef,
    pub on_toggle_team: Callback<TeamStar>,
    pub on_back: Callback<()>,
}

/// The season of one team inside the sports page: its games grouped by month, earliest first.
#[component]
pub fn TeamSeasonView(props: &TeamSeasonViewProps) -> Html {
    let translate = use_translation();
    let ui = use_state(|| SeasonUi::Loading);
    let retry_tick = use_state(|| 0u64);
    let guard = use_memo((), |()| Rc::new(RefCell::new(LoadGuard::<(String, String)>::default())));
    let alive = use_memo((), |()| Rc::new(Cell::new(true)));
    let root_ref = use_node_ref();
    let back_ref = use_node_ref();

    {
        let (guard, alive) = ((*guard).clone(), (*alive).clone());
        use_effect_with((), move |()| {
            alive.set(true);
            move || {
                alive.set(false);
                guard.borrow_mut().invalidate();
            }
        });
    }
    {
        // Focus starts on the back button and Escape goes back, like the title details.
        let back_ref = back_ref.clone();
        use_effect_with((), move |()| {
            if let Some(button) = back_ref.cast::<web_sys::HtmlElement>() {
                let _ = button.focus();
            }
            || ()
        });
        let on_back = props.on_back.clone();
        use_key_down((), move |event: &KeyboardEvent| {
            if event.key() == "Escape" && !event.default_prevented() {
                event.prevent_default();
                on_back.emit(());
            }
        });
    }
    {
        let (service, guard, alive, set_ui) = (props.service.clone(), (*guard).clone(), (*alive).clone(), ui.setter());
        let key = (props.team_id.clone(), props.league.clone());
        let tick = *retry_tick;
        use_effect_with((key.clone(), tick), move |(key, _)| {
            let key = key.clone();
            set_ui.set(SeasonUi::Loading);
            let generation = guard.borrow_mut().begin(key.clone());
            let (service, set_ui) = (service.clone(), set_ui.clone());
            spawn_local(async move {
                let result = service.player_team_season(&key.0, &key.1).await;
                if !alive.get() || !guard.borrow().is_current(generation, &key) {
                    return;
                }
                let next = match result {
                    Ok(answer) if answer.available => SeasonUi::Ready(Rc::new(answer)),
                    Ok(answer) => match answer.reason.as_deref() {
                        Some("unsupported") => SeasonUi::Unsupported,
                        Some("busy") => {
                            SeasonUi::Limited { until_ms: blocked_until(now_ms(), RATE_LIMIT_DEFAULT_WAIT_SECS) }
                        }
                        _ => SeasonUi::Failed,
                    },
                    Err(PlayerCallError::RateLimited { retry_after_secs }) => {
                        SeasonUi::Limited { until_ms: blocked_until(now_ms(), retry_after_secs) }
                    }
                    Err(PlayerCallError::Failed) => SeasonUi::Failed,
                };
                set_ui.set(next);
            });
            || ()
        });
    }

    let ready_answer = match &*ui {
        SeasonUi::Ready(answer) => Some(answer.clone()),
        _ => None,
    };
    {
        // On opening, the next game that has not ended stands at the top of the page box.
        let (root, container) = (root_ref.clone(), props.scroll_container.clone());
        use_effect_with(ready_answer.clone(), move |answer| {
            if let Some(answer) = answer {
                let games = group_season_games(&answer.games, local_month)
                    .into_iter()
                    .flat_map(|month| month.games)
                    .collect::<Vec<_>>();
                let now = if answer.now > 0 { answer.now } else { chrono::Utc::now().timestamp() };
                if let Some(index) = next_game_index(&games, now) {
                    if let (Some(root), Some(container)) =
                        (root.cast::<web_sys::Element>(), container.cast::<web_sys::HtmlElement>())
                    {
                        let selector = format!("[data-season-game-index=\"{index}\"]");
                        if let Ok(Some(target)) = root.query_selector(&selector) {
                            let target_top = target.get_bounding_client_rect().top();
                            let container_top = container.get_bounding_client_rect().top();
                            // The sticky head stays at the top, so the target lands below it.
                            let head_height = root
                                .query_selector(".tp__web-player-sports__season-head")
                                .ok()
                                .flatten()
                                .map_or(0.0, |head| head.get_bounding_client_rect().height());
                            #[allow(clippy::cast_possible_truncation)]
                            container.set_scroll_top(
                                container.scroll_top() + (target_top - container_top - head_height) as i32,
                            );
                        }
                    }
                }
            }
            || ()
        });
    }

    let handle_back = {
        let on_back = props.on_back.clone();
        Callback::from(move |_: String| on_back.emit(()))
    };
    let limited_until = match &*ui {
        SeasonUi::Limited { until_ms } => *until_ms,
        _ => 0,
    };
    let on_retry = {
        let tick = retry_tick.clone();
        Callback::from(move |()| {
            if retry_allowed(now_ms(), limited_until) {
                tick.set(tick.wrapping_add(1));
            }
        })
    };

    let body = match &*ui {
        SeasonUi::Loading => html! {
            <div class="tp__web-player-sports__status"><LoadingIndicator loading={true} /></div>
        },
        SeasonUi::Unsupported => {
            html! { <NoContent icon="Calendar" text={translate.t("LABEL.WEB_PLAYER_SPORTS_SEASON_NONE")} /> }
        }
        SeasonUi::Limited { .. } => html! {
            <NoContent
                icon="Error"
                text={translate.t("LABEL.WEB_PLAYER_SPORTS_SEASON_BUSY")}
                action_label={translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={Some(on_retry.clone())}
            />
        },
        SeasonUi::Failed => html! {
            <NoContent
                icon="Error"
                text={translate.t("LABEL.WEB_PLAYER_SPORTS_SEASON_FAILED")}
                action_label={translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={Some(on_retry.clone())}
            />
        },
        SeasonUi::Ready(answer) => ready_body(&translate, answer, props),
    };

    let bye_week = match &*ui {
        SeasonUi::Ready(answer) => answer.bye_week.map(|week| {
            html! {
                <p class="tp__web-player-sports__season-bye">
                    { translate.t("LABEL.WEB_PLAYER_SPORTS_BYE_WEEK").replace("{week}", &week.to_string()) }
                </p>
            }
        }),
        _ => None,
    };

    html! {
        <div class="tp__web-player-sports__season" ref={root_ref}>
            <div class="tp__web-player-sports__season-head">
                <TextButton
                    name="season-back"
                    icon="Back"
                    title={translate.t("LABEL.BACK")}
                    class="tp__web-player-sports__season-back"
                    button_ref={Some(back_ref.clone())}
                    onclick={handle_back}
                />
                <h2 class="tp__web-player-sports__season-title">{ &props.team_name }</h2>
                { favourite_star(&translate, Some(&props.team_id), &props.team_name, &props.league, props.favourite, "season-star".to_string(), props.on_toggle_team.clone()) }
            </div>
            if let Some(bye_week) = bye_week {
                { bye_week }
            }
            { body }
        </div>
    }
}

fn state_text(translate: &YewI18n, game: &SportsEvent) -> String {
    match status_kind(&game.status) {
        super::model::StatusKind::Live => translate.t("LABEL.LIVE"),
        super::model::StatusKind::Final => translate.t("LABEL.WEB_PLAYER_SPORTS_FINAL"),
        super::model::StatusKind::Postponed => translate.t("LABEL.WEB_PLAYER_SPORTS_POSTPONED"),
        super::model::StatusKind::Cancelled => translate.t("LABEL.WEB_PLAYER_SPORTS_CANCELLED"),
        _ => String::new(),
    }
}

fn game_row(
    translate: &YewI18n,
    game: &SportsEvent,
    index: usize,
    team_id: &str,
    team_name: &str,
    locale: &str,
) -> Html {
    let (opponent_name, opponent_logo, side_text) = match opponent_of(game, team_id, team_name) {
        Some((team, side)) => {
            let logo = team.logo.as_deref().map(str::trim).filter(|url| !url.is_empty()).map(str::to_string);
            let side_key = match side {
                SeasonSide::Home => "LABEL.WEB_PLAYER_SPORTS_HOME",
                SeasonSide::Away => "LABEL.WEB_PLAYER_SPORTS_AWAY",
            };
            (team.name.clone(), logo, translate.t(side_key))
        }
        None => (game.name.clone(), None, String::new()),
    };
    let score = own_score_text(game, team_id, team_name);
    let result = team_result(game, team_id, team_name);
    let (letter, full) = match result {
        Some(TeamResult::Win) => {
            (translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_WINS_SHORT"), translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_WINS"))
        }
        Some(TeamResult::Loss) => (
            translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_LOSSES_SHORT"),
            translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_LOSSES"),
        ),
        Some(TeamResult::Draw) => {
            (translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_DRAWS_SHORT"), translate.t("LABEL.WEB_PLAYER_SPORTS_STAT_DRAWS"))
        }
        None => (String::new(), String::new()),
    };
    let score_title = (!full.is_empty()).then(|| full.clone());
    let score_label = result.map(|_| format!("{full}: {score}"));
    let state = state_text(translate, game);
    html! {
        <li class="tp__web-player-sports__season-game" data-season-game-index={index.to_string()}>
            <span class="tp__web-player-sports__season-when">{ format_date_time(game.start, locale) }</span>
            <span class="tp__web-player-sports__season-opponent">
                <TeamLogo url={opponent_logo} name={opponent_name.clone()} />
                <span class="tp__web-player-sports__season-opponent-name">{ opponent_name }</span>
            </span>
            <span class="tp__web-player-sports__season-side">{ side_text }</span>
            <span class="tp__web-player-sports__season-score" title={score_title} aria-label={score_label}>
                if !letter.is_empty() {
                    <span aria-hidden="true">{ format!("{letter} ") }</span>
                }
                { score }
            </span>
            <span class="tp__web-player-sports__season-state">{ state }</span>
        </li>
    }
}

fn ready_body(translate: &YewI18n, answer: &TeamSeasonAnswer, props: &TeamSeasonViewProps) -> Html {
    let months = group_season_games(&answer.games, local_month);
    if months.is_empty() {
        return html! { <NoContent icon="Calendar" text={translate.t("LABEL.WEB_PLAYER_SPORTS_SEASON_NONE")} /> };
    }
    let mut index = 0usize;
    html! {
        <>
            { for months.into_iter().map(|month| {
                let heading = month.games.first().map_or_else(String::new, |game| format_month(game.start, &props.locale));
                let rows = month.games.iter().map(|game| {
                    let row = game_row(translate, game, index, &props.team_id, &props.team_name, &props.locale);
                    index += 1;
                    row
                }).collect::<Vec<_>>();
                html! {
                    <section class="tp__web-player-sports__season-month">
                        <h3 class="tp__web-player-sports__season-month-title">{ heading }</h3>
                        <ul class="tp__web-player-sports__season-games">
                            { for rows }
                        </ul>
                    </section>
                }
            }) }
        </>
    }
}
