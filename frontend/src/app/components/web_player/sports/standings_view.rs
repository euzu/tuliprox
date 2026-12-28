use super::{
    super::guide_panel::format_date_time,
    card::{favourite_star, TeamLogo, TeamOpen, TeamStar},
    model::error_blocked_until,
    season_model::retry_allowed,
    standings_model::{
        legend_entries, standings_refresh_due, stat_columns, stat_value, table_has_rank, valid_note_color, LoadGuard,
        StandingsCache, StandingsCacheEntry, StatColumn,
    },
};
use crate::{
    app::components::{LoadingIndicator, NoContent},
    i18n::{use_translation, YewI18n},
    services::{StandingsAnswer, StandingsGroup, StandingsRow, WebSportsService},
};
use gloo_timers::callback::Interval;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

/// How often the visible table checks whether its ten minutes are over.
const STANDINGS_TICK_MS: u32 = 60_000;

fn now_ms() -> i64 { js_sys::Date::now() as i64 }

#[derive(Debug, Clone, PartialEq)]
enum StandingsStatus {
    Loading,
    Ready,
    Failed,
}

/// The shown table: the league it belongs to and its answer while it loads.
#[derive(Clone, PartialEq)]
struct StandingsUi {
    league: Option<String>,
    answer: Option<Rc<StandingsAnswer>>,
    status: StandingsStatus,
}

impl Default for StandingsUi {
    fn default() -> Self { Self { league: None, answer: None, status: StandingsStatus::Loading } }
}

#[derive(Clone)]
struct StandingsCtx {
    service: Rc<WebSportsService>,
    cache: Rc<RefCell<StandingsCache>>,
    guard: Rc<RefCell<LoadGuard<String>>>,
    alive: Rc<Cell<bool>>,
    blocked_until: Rc<Cell<i64>>,
    last_loaded: Rc<Cell<Option<i64>>>,
    set_ui: UseStateSetter<StandingsUi>,
}

impl StandingsCtx {
    fn is_current(&self, generation: u64, league: &str) -> bool {
        self.alive.get() && self.guard.borrow().is_current(generation, &league.to_string())
    }

    /// Shows the cached table of the league. Returns its read moment, if it was cached.
    fn show_cached(&self, league: &str) -> Option<i64> {
        let entry = self.cache.borrow_mut().get(league)?;
        self.last_loaded.set(Some(entry.loaded_at_ms));
        self.set_ui.set(StandingsUi {
            league: Some(league.to_string()),
            answer: Some(entry.answer),
            status: StandingsStatus::Ready,
        });
        Some(entry.loaded_at_ms)
    }

    /// Reads the table of one league. A background read keeps the shown table while it runs.
    /// While a 429 wait runs, no read starts; a foreground league stays in its
    /// loading state, so the timer reads it once the wait is over.
    fn spawn_fetch(&self, league: String, background: bool) {
        if !retry_allowed(now_ms(), self.blocked_until.get()) {
            if !background {
                self.set_ui.set(StandingsUi { league: Some(league), answer: None, status: StandingsStatus::Loading });
                self.last_loaded.set(None);
            }
            return;
        }
        if !background {
            self.set_ui.set(StandingsUi {
                league: Some(league.clone()),
                answer: None,
                status: StandingsStatus::Loading,
            });
            self.last_loaded.set(None);
        }
        let ctx = self.clone();
        spawn_local(async move {
            let generation = ctx.guard.borrow_mut().begin(league.clone());
            match ctx.service.player_standings(&league).await {
                Ok(answer) => {
                    if !ctx.is_current(generation, &league) {
                        return;
                    }
                    let loaded_at = now_ms();
                    let answer = Rc::new(answer);
                    ctx.cache
                        .borrow_mut()
                        .put(&league, StandingsCacheEntry { answer: Rc::clone(&answer), loaded_at_ms: loaded_at });
                    ctx.last_loaded.set(Some(loaded_at));
                    ctx.set_ui.set(StandingsUi {
                        league: Some(league),
                        answer: Some(answer),
                        status: StandingsStatus::Ready,
                    });
                }
                Err(error) => {
                    if ctx.is_current(generation, &league) {
                        ctx.blocked_until.set(error_blocked_until(now_ms(), &error));
                        if error_shows_retry(background, ctx.last_loaded.get()) {
                            ctx.set_ui.set(StandingsUi {
                                league: Some(league),
                                answer: None,
                                status: StandingsStatus::Failed,
                            });
                        }
                    }
                }
            }
        });
    }
}

/// Whether the timer's periodic refresh runs in the background (keeping a shown table).
const fn timer_refresh_is_background(last_loaded_ms: Option<i64>) -> bool { last_loaded_ms.is_some() }

/// Whether a failed fetch switches the UI to `Failed` with a Retry action.
const fn error_shows_retry(background: bool, last_loaded_ms: Option<i64>) -> bool {
    !background || last_loaded_ms.is_none()
}

#[derive(Properties, Clone, PartialEq)]
pub struct StandingsViewProps {
    /// Whether the Tables view is the shown one; hidden tables neither read nor poll.
    pub active: bool,
    /// The league to show: the shared choice, or the first league.
    pub effective_league: Option<String>,
    /// Whether the document is visible; a hidden page never polls.
    pub visible: bool,
    pub locale: String,
    pub favourite_ids: Rc<HashSet<String>>,
    pub service: Rc<WebSportsService>,
    pub on_toggle_team: Callback<TeamStar>,
    #[prop_or_default]
    pub on_open_team: Option<Callback<TeamOpen>>,
}

/// The Tables view: the cached table of the chosen league, kept for quick switching.
#[component]
pub fn StandingsView(props: &StandingsViewProps) -> Html {
    let translate = use_translation();
    let ui = use_state(StandingsUi::default);
    let cache = use_mut_ref(StandingsCache::new);
    let guard = use_memo((), |()| Rc::new(RefCell::new(LoadGuard::<String>::default())));
    let alive = use_memo((), |()| Rc::new(Cell::new(true)));
    let blocked_until = use_memo((), |()| Rc::new(Cell::new(0)));
    let last_loaded = use_memo((), |()| Rc::new(Cell::new(None::<i64>)));
    let league_mirror = use_mut_ref(|| None::<String>);

    let memo_service = Rc::clone(&props.service);
    let memo_cache = cache.clone();
    let memo_guard = (*guard).clone();
    let memo_alive = (*alive).clone();
    let memo_blocked = (*blocked_until).clone();
    let memo_loaded = (*last_loaded).clone();
    let memo_set_ui = ui.setter();
    let ctx = use_memo((), move |()| StandingsCtx {
        service: memo_service,
        cache: memo_cache,
        guard: memo_guard,
        alive: memo_alive,
        blocked_until: memo_blocked,
        last_loaded: memo_loaded,
        set_ui: memo_set_ui,
    });
    let ctx = (*ctx).clone();

    {
        let ctx = ctx.clone();
        use_effect_with((), move |()| {
            ctx.alive.set(true);
            move || {
                ctx.alive.set(false);
                ctx.guard.borrow_mut().invalidate();
            }
        });
    }
    {
        // Showing a league reads its cached table at once and a stale one again in the
        // background; a league without a cached table loads first.
        let ctx = ctx.clone();
        let league = props.effective_league.clone();
        let (active, visible) = (props.active, props.visible);
        use_effect_with((active, league.clone(), visible), move |(active, league, visible)| {
            if *active {
                if let Some(league) = league {
                    // A league switch ends the previous league's open read, also when
                    // the new table comes from the cache without a new read.
                    ctx.guard.borrow_mut().invalidate_other(league);
                    match ctx.show_cached(league) {
                        Some(loaded_at) => {
                            if standings_refresh_due(now_ms(), Some(loaded_at), *visible)
                                && now_ms() >= ctx.blocked_until.get()
                            {
                                ctx.spawn_fetch(league.clone(), true);
                            }
                        }
                        None => ctx.spawn_fetch(league.clone(), false),
                    }
                }
            }
            || ()
        });
    }
    {
        // A visible table reads again only when its last read is ten minutes old at least.
        let ctx = ctx.clone();
        let mirror = league_mirror.clone();
        let on = props.active && props.visible;
        use_effect_with(on, move |&on| {
            let timer = on.then(|| {
                let (ctx, mirror) = (ctx.clone(), mirror.clone());
                Interval::new(STANDINGS_TICK_MS, move || {
                    let league = mirror.borrow().clone();
                    let due = standings_refresh_due(now_ms(), ctx.last_loaded.get(), true);
                    if due && now_ms() >= ctx.blocked_until.get() {
                        if let Some(league) = league {
                            ctx.spawn_fetch(league, timer_refresh_is_background(ctx.last_loaded.get()));
                        }
                    }
                })
            });
            move || drop(timer)
        });
    }

    *league_mirror.borrow_mut() = props.effective_league.clone();

    let effective = props.effective_league.clone();
    let shown = ui.answer.as_ref().filter(|answer| {
        ui.league.is_some()
            && ui.league == effective
            && (answer.league.is_empty() || Some(&answer.league) == effective.as_ref())
    });
    let on_retry = {
        let ctx = ctx.clone();
        let league = effective.clone();
        Callback::from(move |()| {
            if let Some(league) = &league {
                if retry_allowed(now_ms(), ctx.blocked_until.get()) {
                    ctx.spawn_fetch(league.clone(), false);
                }
            }
        })
    };

    let content = if effective.is_none() || (ui.status == StandingsStatus::Loading && shown.is_none()) {
        html! { <div class="tp__web-player-sports__status"><LoadingIndicator loading={true} /></div> }
    } else if ui.status == StandingsStatus::Failed && shown.is_none() {
        html! {
            <NoContent
                icon="Error"
                text={translate.t("LABEL.WEB_PLAYER_SPORTS_LOAD_FAILED")}
                action_label={translate.t("LABEL.RETRY")}
                action_icon="Refresh"
                onaction={Some(on_retry)}
            />
        }
    } else if let Some(answer) = shown {
        if answer.available {
            let columns = stat_columns(&answer.groups);
            let updated = answer.updated;
            html! {
                <>
                    { for answer.groups.iter().map(|group| {
                        group_view(&translate, group, &answer.groups, &columns, &props.favourite_ids, &props.on_toggle_team, &props.on_open_team, &answer.league)
                    }) }
                    if let Some(updated) = updated {
                        <p class="tp__web-player-sports__standings-updated">
                            { translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_UPDATED").replace("{time}", &format_date_time(updated, &props.locale)) }
                        </p>
                    }
                </>
            }
        } else {
            html! { <p class="tp__web-player-sports__empty">{ translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_NONE") }</p> }
        }
    } else {
        html! { <div class="tp__web-player-sports__status"><LoadingIndicator loading={true} /></div> }
    };

    html! { <div class="tp__web-player-sports__standings">{ content }</div> }
}

fn head_text(translate: &YewI18n, column: &StatColumn) -> (String, String) {
    let short = column.short_key().map(|key| translate.t(key)).unwrap_or_else(|| column.key.clone());
    let full = column.full_key().map(|key| translate.t(key)).unwrap_or_else(|| short.clone());
    (short, full)
}

fn team_cell(
    translate: &YewI18n,
    row: &StandingsRow,
    league: &str,
    favourite_ids: &HashSet<String>,
    on_toggle_team: &Callback<TeamStar>,
    on_open_team: &Option<Callback<TeamOpen>>,
) -> Html {
    let team = &row.team;
    let id = team.id.as_deref().filter(|id| !id.is_empty());
    let favourite = id.is_some_and(|id| favourite_ids.contains(id));
    let abbreviation = team.abbreviation.as_deref().map(str::trim).filter(|text| !text.is_empty());
    let logo_url = team.logo.as_deref().map(str::trim).filter(|url| !url.is_empty()).map(str::to_string);
    let has_abbr = abbreviation.is_some();
    let abbr_html = abbreviation
        .map(|text| html! { <span class="tp__web-player-sports__team-name-abbr" aria-hidden="true">{ text.to_string() }</span> })
        .unwrap_or_default();
    // One button for both widths: the full name, or the abbreviation beside the logo on a narrow page.
    // Its accessible name is always the full name.
    let name_html = if let (Some(on_open), Some(id)) = (on_open_team.clone(), id) {
        let opened = TeamOpen { id: id.to_string(), name: team.name.clone(), league: league.to_string() };
        let onclick = Callback::from(move |_: MouseEvent| on_open.emit(opened.clone()));
        let class = classes!(
            "tp__web-player-sports__team-open",
            has_abbr.then_some("tp__web-player-sports__team-open--has-abbr")
        )
        .to_string();
        html! {
            <span class="tp__web-player-sports__team-open-wrap" data-season-open-key={id.to_string()}>
                <button type="button" class={class} aria-label={team.name.clone()} {onclick}>
                    <span class="tp__web-player-sports__team-name-full">{ &team.name }</span>
                    { abbr_html.clone() }
                </button>
            </span>
        }
    } else {
        let class = classes!(
            "tp__web-player-sports__team-name-text",
            has_abbr.then_some("tp__web-player-sports__team-name-text--has-abbr")
        )
        .to_string();
        html! {
            <span class={class}>
                <span class="tp__web-player-sports__team-name-full">{ &team.name }</span>
                { abbr_html }
            </span>
        }
    };
    html! {
        <div class="tp__web-player-sports__standings-team">
            <TeamLogo url={logo_url} name={team.name.clone()} />
            { name_html }
            { favourite_star(translate, id, &team.name, league, favourite, format!("standings-star-{league}-{}", id.unwrap_or("")), on_toggle_team.clone()) }
        </div>
    }
}

#[allow(clippy::too_many_arguments)]
fn group_view(
    translate: &YewI18n,
    group: &StandingsGroup,
    groups: &[StandingsGroup],
    columns: &[StatColumn],
    favourite_ids: &HashSet<String>,
    on_toggle_team: &Callback<TeamStar>,
    on_open_team: &Option<Callback<TeamOpen>>,
    league: &str,
) -> Html {
    let rank_full = translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_RANK");
    let rank_short = translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_RANK_SHORT");
    let has_rank = table_has_rank(groups);
    let team_head = translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_TEAM");
    let legend = legend_entries(&group.rows);
    let heading = if groups.len() > 1 && !group.name.trim().is_empty() {
        html! { <h2 class="tp__web-player-sports__group-title">{ group.name.clone() }</h2> }
    } else {
        Html::default()
    };
    html! {
        <section class="tp__web-player-sports__standings-group">
            { heading }
            <div class="tp__web-player-sports__standings-block">
                <table class={classes!("tp__web-player-sports__standings-table", (!has_rank).then_some("tp__web-player-sports__standings-table--no-rank"))}>
                    <thead>
                        <tr>
                            <th class="tp__web-player-sports__standings-note-cell" scope="col" aria-hidden="true"></th>
                            if has_rank {
                                <th class="tp__web-player-sports__standings-rank-cell tp__web-player-sports__standings-num" scope="col" title={rank_full.clone()} aria-label={rank_full.clone()}>
                                    <span aria-hidden="true">{ rank_short.clone() }</span>
                                </th>
                            }
                            <th class="tp__web-player-sports__standings-team-cell" scope="col">{ team_head }</th>
                            { for columns.iter().map(|column| {
                                let (short, full) = head_text(translate, column);
                                html! {
                                    <th key={column.key.clone()} class="tp__web-player-sports__standings-num" scope="col" title={full.clone()} aria-label={full}>
                                        <span dir={if column.key == "diff" { "ltr" } else { "auto" }} aria-hidden="true">{ short }</span>
                                    </th>
                                }
                            }) }
                        </tr>
                    </thead>
                    <tbody>
                        { for group.rows.iter().map(|row| {
                            let team_id = row.team.id.as_deref().filter(|id| !id.is_empty());
                            let favourite = team_id.is_some_and(|id| favourite_ids.contains(id));
                            let note_style = row.note.as_ref().and_then(|note| valid_note_color(note.color.as_deref()))
                                .map(|color| format!("background: {color}"));
                            let rank = row.rank.map_or_else(String::new, |rank| rank.to_string());
                            html! {
                                <tr key={team_id.unwrap_or(&row.team.name).to_string()} class={classes!(favourite.then_some("tp__web-player-sports__standings-row--favourite"))}>
                                    <td class="tp__web-player-sports__standings-note-cell" style={note_style} aria-hidden="true"></td>
                                    if has_rank {
                                        <td class="tp__web-player-sports__standings-rank-cell tp__web-player-sports__standings-num">{ rank.clone() }</td>
                                    }
                                    <td class="tp__web-player-sports__standings-team-cell">
                                        { team_cell(translate, row, league, favourite_ids, on_toggle_team, on_open_team) }
                                    </td>
                                    { for columns.iter().map(|column| {
                                        html! {
                                            <td key={column.key.clone()} class="tp__web-player-sports__standings-num">
                                                { stat_value(row, &column.key).to_string() }
                                            </td>
                                        }
                                    }) }
                                </tr>
                            }
                        }) }
                    </tbody>
                </table>
            </div>
            if !legend.is_empty() {
                <ul class="tp__web-player-sports__standings-legend" aria-label={translate.t("LABEL.WEB_PLAYER_SPORTS_TABLE_LEGEND")}>
                    { for legend.into_iter().map(|entry| {
                        html! {
                            <li>
                                if let Some(color) = &entry.color {
                                    <span class="tp__web-player-sports__standings-legend-swatch" style={format!("background-color: {color}")} aria-hidden="true"></span>
                                }
                                <span>{ entry.text }</span>
                            </li>
                        }
                    }) }
                </ul>
            }
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::{error_shows_retry, timer_refresh_is_background};

    #[test]
    fn uncached_league_loaded_by_timer_shows_retry_on_failure() {
        let last_loaded = None;
        let background = timer_refresh_is_background(last_loaded);
        assert!(!background, "an uncached league has no table to keep in the background");
        assert!(error_shows_retry(background, last_loaded));
        assert!(error_shows_retry(true, last_loaded));
        assert!(timer_refresh_is_background(Some(1_000)));
        assert!(!error_shows_retry(true, Some(1_000)));
    }
}
