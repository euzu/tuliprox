use super::{
    super::guide_panel::format_time_of_day,
    model::{channel_line, extra_label, is_two_sided, live_clock_text, state_label_key, ChannelLine},
};
use crate::{
    app::components::{AppIcon, TextButton},
    i18n::{use_translation, YewI18n},
    services::{SportsEvent, SportsLeague},
};
use yew::prelude::*;

/// One team whose star was clicked: its stable key, display name and league code for the shelf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamStar {
    pub id: String,
    pub name: String,
    pub league: String,
}

/// One team whose name was clicked: its stable key, display name and league code for the season view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamOpen {
    pub id: String,
    pub name: String,
    pub league: String,
}

#[derive(Properties, Clone, PartialEq)]
pub struct SportsCardProps {
    pub event: SportsEvent,
    /// Short league label from the answer's league list, or the event's league code.
    pub league_label: String,
    pub home_favourite: bool,
    pub away_favourite: bool,
    /// Active locale for the start time.
    pub locale: String,
    pub on_activate: Callback<SportsEvent>,
    pub on_toggle_team: Callback<TeamStar>,
    /// Opens the season of a team when its name is clicked; absent keeps the names as text.
    #[prop_or_default]
    pub on_open_team: Option<Callback<TeamOpen>>,
}

fn team_logo_url(event: &SportsEvent, home: bool) -> Option<String> {
    let team = if home { &event.home } else { &event.away };
    team.as_ref()
        .and_then(|team| team.logo.as_deref())
        .map(str::trim)
        .filter(|logo| !logo.is_empty())
        .map(str::to_string)
}

#[derive(Properties, Clone, PartialEq)]
pub(super) struct TeamLogoProps {
    pub(super) url: Option<String>,
    pub(super) name: String,
}

#[component]
pub(super) fn TeamLogo(props: &TeamLogoProps) -> Html {
    let broken = use_state(|| false);
    {
        let broken = broken.clone();
        let url = props.url.clone();
        use_effect_with(url, move |_| {
            broken.set(false);
            || ()
        });
    }
    let onerror = {
        let broken = broken.clone();
        Callback::from(move |_: Event| broken.set(true))
    };
    if let Some(url) = props.url.as_deref().filter(|_| !*broken) {
        html! {
            <span class="tp__web-player-sports__logo">
                <img src={url.to_string()} alt="" loading="lazy" decoding="async" {onerror} />
            </span>
        }
    } else {
        let initial = props.name.trim().chars().next().map_or_else(|| "?".to_string(), |c| c.to_string());
        html! { <span class="tp__web-player-sports__logo tp__web-player-sports__logo--text" aria-hidden="true">{ initial }</span> }
    }
}

/// The star button of one team, shared by the cards, the tables and the season view.
/// A team without a stable key has no star.
pub(super) fn favourite_star(
    translate: &YewI18n,
    id: Option<&str>,
    name: &str,
    league: &str,
    favourite: bool,
    button_name: String,
    on_toggle_team: Callback<TeamStar>,
) -> Html {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Html::default();
    };
    let label = if favourite {
        translate.t("LABEL.WEB_PLAYER_REMOVE_FAVOURITE_TEAM").replace("{team}", name)
    } else {
        translate.t("LABEL.WEB_PLAYER_ADD_FAVOURITE_TEAM").replace("{team}", name)
    };
    let star = TeamStar { id: id.to_string(), name: name.to_string(), league: league.to_string() };
    let onclick = Callback::from(move |_: String| on_toggle_team.emit(star.clone()));
    let icon = if favourite { "Star" } else { "StarOutline" };
    let class = classes!("tp__web-player-sports__star", favourite.then_some("active")).to_string();
    html! {
        <TextButton
            name={button_name}
            {icon}
            title=""
            {class}
            aria_label={Some(label)}
            aria_pressed={Some(favourite.to_string())}
            {onclick}
        />
    }
}

fn star_button(
    translate: &YewI18n,
    event: &SportsEvent,
    home: bool,
    favourite: bool,
    on_toggle_team: Callback<TeamStar>,
) -> Html {
    let team = if home { &event.home } else { &event.away };
    let Some(team) = team.as_ref() else {
        return Html::default();
    };
    let side = if home { "home" } else { "away" };
    favourite_star(
        translate,
        team.id.as_deref(),
        &team.name,
        &event.league,
        favourite,
        format!("team-star-{side}-{}", event.id),
        on_toggle_team,
    )
}

fn header_end_text(translate: &YewI18n, event: &SportsEvent, locale: &str) -> String {
    if let Some(clock) = live_clock_text(event) {
        return clock;
    }
    if let Some(key) = state_label_key(event) {
        return translate.t(key);
    }
    format_time_of_day(event.start, locale)
}

fn team_row(
    translate: &YewI18n,
    event: &SportsEvent,
    home: bool,
    favourite: bool,
    on_toggle_team: Callback<TeamStar>,
    on_open_team: &Option<Callback<TeamOpen>>,
) -> Html {
    let team = if home { &event.home } else { &event.away };
    let Some(team) = team.as_ref() else {
        return Html::default();
    };
    let score = team.score.map_or_else(String::new, |score| score.to_string());
    let team_id = team.id.as_deref().filter(|id| !id.is_empty());
    let abbreviation = team.abbreviation.trim();
    let has_abbr = !abbreviation.is_empty();
    let abbr_html = if has_abbr {
        html! {
            <span class="tp__web-player-sports__team-name-abbr" aria-hidden="true">{ abbreviation.to_string() }</span>
        }
    } else {
        Html::default()
    };
    let name_html = if let (Some(on_open), Some(id)) = (on_open_team.clone(), team_id) {
        let opened = TeamOpen { id: id.to_string(), name: team.name.clone(), league: event.league.clone() };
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
            "tp__web-player-sports__team-name",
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
        <div class="tp__web-player-sports__team">
            <TeamLogo url={team_logo_url(event, home)} name={team.name.clone()} />
            { name_html }
            <span class="tp__web-player-sports__score">{ score }</span>
            { star_button(translate, event, home, favourite, on_toggle_team) }
        </div>
    }
}

fn channel_text(translate: &YewI18n, event: &SportsEvent) -> String {
    match channel_line(event) {
        ChannelLine::One(channel) => channel.name.clone(),
        ChannelLine::Many(count) => {
            translate.t("LABEL.WEB_PLAYER_SPORTS_CHANNELS").replace("{count}", &count.to_string())
        }
        ChannelLine::None => translate.t("LABEL.WEB_PLAYER_SPORTS_NO_CHANNELS"),
    }
}

/// One event card. A button stretched over the card plays or opens the channel choice. The stars
/// lie above it and never start playback, and a card without a channel has no such button.
#[component]
pub fn SportsCard(props: &SportsCardProps) -> Html {
    let translate = use_translation();
    let event = &props.event;
    let playable = !matches!(channel_line(event), ChannelLine::None);
    let header_end = header_end_text(&translate, event, &props.locale);

    let body = if is_two_sided(event) {
        html! {
            <>
                { team_row(&translate, event, true, props.home_favourite, props.on_toggle_team.clone(), &props.on_open_team) }
                { team_row(&translate, event, false, props.away_favourite, props.on_toggle_team.clone(), &props.on_open_team) }
            </>
        }
    } else {
        let extra = extra_label(event).unwrap_or_default();
        html! {
            <div class="tp__web-player-sports__single">
                <span class="tp__web-player-sports__team-name">{ &event.name }</span>
                if !extra.is_empty() {
                    <span class="tp__web-player-sports__extra">{ extra }</span>
                }
            </div>
        }
    };

    let play_button = if playable {
        let on_activate = props.on_activate.clone();
        let activate_event = event.clone();
        let onclick = Callback::from(move |_: MouseEvent| on_activate.emit(activate_event.clone()));
        let label = format!("{}, {}", event.name, channel_text(&translate, event));
        html! { <button type="button" class="tp__web-player-sports__play" aria-label={label} {onclick}></button> }
    } else {
        Html::default()
    };

    html! {
        <article class="tp__web-player-sports__card">
            { play_button }
            <div class="tp__web-player-sports__head">
                <span class="tp__web-player-sports__league">{ &props.league_label }</span>
                <span class="tp__web-player-sports__when">{ header_end }</span>
            </div>
            { body }
            <div class={classes!("tp__web-player-sports__channel", (!playable).then_some("tp__web-player-sports__channel--none"))}>
                <AppIcon name="Live" />
                <span>{ channel_text(&translate, event) }</span>
            </div>
        </article>
    }
}

/// The league chip row shared by the games and the tables view; only the games view offers All.
pub(super) fn league_chip_row(
    translate: &YewI18n,
    chips: &[SportsLeague],
    selected: Option<&str>,
    include_all: bool,
    on_click: &Callback<Option<String>>,
) -> Html {
    if chips.is_empty() {
        return Html::default();
    }
    let all_selected = include_all && selected.is_none();
    let on_all = on_click.clone();
    html! {
        <div class="tp__web-player-sports__leagues" role="group" aria-label={translate.t("LABEL.WEB_PLAYER_SPORTS")}>
            if include_all {
                <button
                    type="button"
                    class={classes!("tp__web-player-sports__chip", all_selected.then_some("tp__web-player-sports__chip--active"))}
                    aria-pressed={all_selected.to_string()}
                    onclick={Callback::from(move |_: MouseEvent| on_all.emit(None))}
                >
                    <span>{ translate.t("LABEL.ALL") }</span>
                </button>
            }
            { for chips.iter().map(|league| {
                let is_selected = selected == Some(league.code.as_str());
                let on_chip = on_click.clone();
                let code = league.code.clone();
                html! {
                    <button
                        type="button"
                        key={league.code.clone()}
                        class={classes!("tp__web-player-sports__chip", is_selected.then_some("tp__web-player-sports__chip--active"))}
                        aria-pressed={is_selected.to_string()}
                        onclick={Callback::from(move |_: MouseEvent| on_chip.emit(Some(code.clone())))}
                    >
                        if let Some(logo) = league.logo.as_deref().map(str::trim).filter(|logo| !logo.is_empty()) {
                            <TeamLogo url={Some(logo.to_string())} name={league.short_label().to_string()} />
                        }
                        <span>{ league.short_label().to_string() }</span>
                    </button>
                }
            }) }
        </div>
    }
}
