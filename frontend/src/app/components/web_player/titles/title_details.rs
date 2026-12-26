use super::{
    super::{
        home::{catalog_entry, is_forbidden_error, HomeAction, HomeRow, RowStatus},
        progress::{
            episode_progress_percent, format_playback_time, progress_list_complete, resume_position_secs,
            PlayProgressTarget, PROGRESS_LIST_LIMIT,
        },
        WebProgressGate,
    },
    backdrop::BackdropStage,
    model::{
        choose_backdrop, episode_name, episode_play_requests, episode_play_title, format_rating, series_hero_episode,
        BackdropImage, CachedTitleDetails, PlayRequest, RequestGuard,
    },
};
use crate::{
    app::components::{web_player::FavouriteButton, AppIcon, LoadingIndicator, NoContent, TabItem, TabSet, TextButton},
    error::Error,
    hooks::use_key_down,
    i18n::{use_active_locale, use_translation, YewI18n},
    services::{TitleKind, WebCatalogService, WebProgressService},
};
use shared::model::{
    CatalogDetailsDto, CatalogEpisodeDto, CatalogSeriesDetailsDto, CatalogTitleDto, PlayerFavouriteKind,
    WatchProgressDto, WatchProgressKind,
};
use std::{collections::HashMap, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

#[derive(Debug, Clone, PartialEq)]
enum DetailLoadState {
    Loading,
    Movie(CatalogDetailsDto),
    /// The flag tells that the provider is still asked for the episodes.
    Series(CatalogSeriesDetailsDto, bool),
    NotFound,
    Error,
}

#[derive(Properties, Clone, PartialEq)]
pub struct TitleDetailsProps {
    pub kind: TitleKind,
    pub virtual_id: u32,
    #[prop_or_default]
    pub initial_title: Option<CatalogTitleDto>,
    #[prop_or_default]
    pub progress_refresh_tick: u64,
    /// A playing title lies over the page, which then leaves the keys alone.
    #[prop_or_default]
    pub covered: bool,
    pub on_back: Callback<()>,
    pub on_play: Callback<PlayRequest>,
    #[prop_or_default]
    pub on_backdrop: Option<Callback<Option<BackdropImage>>>,
    #[prop_or_default]
    pub on_cache_details: Option<Callback<(TitleKind, u32, CachedTitleDetails)>>,
    /// Opens the details of a related title the way the poster grid opens them.
    #[prop_or_default]
    pub on_open_title: Option<Callback<Rc<CatalogTitleDto>>>,
}

#[derive(Properties, Clone)]
struct EpisodeCardProps {
    series_virtual_id: u32,
    series_title: String,
    episode: CatalogEpisodeDto,
    /// Pictures of the series, for an episode without one that loads.
    series_pictures: Rc<Vec<String>>,
    progress_percent: Option<u32>,
    start_secs: Option<u32>,
    /// The episode after this one, ready to play.
    next_episode: Option<Rc<PlayRequest>>,
    on_play: Callback<PlayRequest>,
}

impl PartialEq for EpisodeCardProps {
    fn eq(&self, other: &Self) -> bool {
        let same_next = match (&self.next_episode, &other.next_episode) {
            (None, None) => true,
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        };
        same_next
            && self.series_virtual_id == other.series_virtual_id
            && self.series_title == other.series_title
            && self.episode == other.episode
            && self.series_pictures == other.series_pictures
            && self.progress_percent == other.progress_percent
            && self.start_secs == other.start_secs
            && self.on_play == other.on_play
    }
}

/// The picture of an episode after `broken` of them failed: its own one, then those of the series.
/// A repeated address counts once, or the fallback would load the same picture again under the same key.
fn episode_picture<'a>(still: Option<&'a str>, series: &'a [String], broken: usize) -> Option<&'a str> {
    let mut urls: Vec<&'a str> = Vec::new();
    for url in still.into_iter().chain(series.iter().map(String::as_str)).map(str::trim).filter(|url| !url.is_empty()) {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls.into_iter().nth(broken)
}

#[component]
fn EpisodeCard(props: &EpisodeCardProps) -> Html {
    let translate = use_translation();
    // How many of the pictures failed to load.
    let broken = use_state(|| 0_usize);
    {
        let broken = broken.clone();
        use_effect_with((props.episode.still.clone(), Rc::clone(&props.series_pictures)), move |_| {
            broken.set(0);
            || ()
        });
    }

    let episode = &props.episode;
    let play_title = episode_play_title(&props.series_title, episode);
    let heading = format!("{}. {}", episode.episode, episode_name(episode));
    let aria_label = translate
        .t("LABEL.WEB_PLAYER_PLAY_EPISODE")
        .replace("{episode}", &episode.episode.to_string())
        .replace("{title}", &episode.title);
    let onclick = {
        let on_play = props.on_play.clone();
        let virtual_id = episode.virtual_id;
        let series_id = props.series_virtual_id;
        let start_secs = props.start_secs;
        let next_episode = props.next_episode.clone();
        Callback::from(move |_: MouseEvent| {
            on_play.emit(
                PlayRequest::new(
                    virtual_id,
                    play_title.clone(),
                    Some(PlayProgressTarget {
                        kind: WatchProgressKind::Episode,
                        item_id: virtual_id,
                        series_id: Some(series_id),
                        start_secs,
                    }),
                )
                .with_next_episode(next_episode.clone()),
            );
        })
    };
    let onerror = {
        let broken = broken.clone();
        Callback::from(move |_: Event| broken.set(*broken + 1))
    };
    let picture = episode_picture(episode.still.as_deref(), &props.series_pictures, *broken);

    html! {
        <button type="button" class="tp__web-titles-details__episode" aria-label={aria_label} {onclick}>
            <div class="tp__web-titles-details__episode-still">
                if let Some(url) = picture {
                    <img key={url.to_string()} src={url.to_string()} alt="" loading="lazy" decoding="async" {onerror} />
                } else {
                    <div class="tp__web-titles-details__episode-fallback" aria-hidden="true">
                        <AppIcon name="Play" />
                    </div>
                }
                <span class="tp__web-titles-details__episode-play-badge" aria-hidden="true">
                    <AppIcon name="Play" />
                </span>
                if let Some(percent) = props.progress_percent {
                    <div class="tp__web-titles-details__episode-progress" aria-hidden="true">
                        <div class="tp__web-titles-details__episode-progress-fill" style={format!("width:{percent}%")} />
                    </div>
                }
            </div>
            <div class="tp__web-titles-details__episode-body">
                <div class="tp__web-titles-details__episode-head">
                    <span class="tp__web-titles-details__episode-title" title={heading.clone()}>{ heading }</span>
                    if let Some(duration) = episode.duration.as_deref().filter(|d| !d.trim().is_empty()) {
                        <span class="tp__web-titles-details__episode-duration">{ duration }</span>
                    }
                </div>
                if let Some(plot) = episode.plot.as_deref().filter(|p| !p.trim().is_empty()) {
                    <p class="tp__web-titles-details__episode-plot">{ plot }</p>
                }
            </div>
        </button>
    }
}

struct HeroPlayAction {
    primary_label: String,
    on_primary: Callback<String>,
    beginning_label: Option<String>,
    on_beginning: Option<Callback<String>>,
}

/// What the hero play buttons start.
struct HeroPlayTarget {
    virtual_id: u32,
    title: String,
    kind: WatchProgressKind,
    series_id: Option<u32>,
    resume_secs: Option<u32>,
    next_episode: Option<Rc<PlayRequest>>,
}

fn build_hero_play_action(
    translate: &YewI18n,
    on_play: &Callback<PlayRequest>,
    target: HeroPlayTarget,
) -> HeroPlayAction {
    let HeroPlayTarget { virtual_id, title, kind: target_kind, series_id, resume_secs, next_episode } = target;
    let make_cb = |start_secs: Option<u32>| {
        let on_play = on_play.clone();
        let title = title.clone();
        let next_episode = next_episode.clone();
        Callback::from(move |_: String| {
            on_play.emit(
                PlayRequest::new(
                    virtual_id,
                    title.clone(),
                    Some(PlayProgressTarget { kind: target_kind, item_id: virtual_id, series_id, start_secs }),
                )
                .with_next_episode(next_episode.clone()),
            );
        })
    };
    if let Some(pos) = resume_secs.filter(|&pos| pos > 0) {
        let primary_label = translate.t("LABEL.WEB_PLAYER_RESUME_FROM").replace("{time}", &format_playback_time(pos));
        HeroPlayAction {
            primary_label,
            on_primary: make_cb(Some(pos)),
            beginning_label: Some(translate.t("LABEL.WEB_PLAYER_PLAY_FROM_BEGINNING")),
            on_beginning: Some(make_cb(Some(0))),
        }
    } else {
        HeroPlayAction {
            primary_label: translate.t("LABEL.WEB_PLAYER_PLAY"),
            on_primary: make_cb(resume_secs),
            beginning_label: None,
            on_beginning: None,
        }
    }
}

fn collect_detail_facts(details: &CatalogDetailsDto) -> Vec<String> {
    let mut facts = Vec::new();
    if let Some(year) = details.year {
        facts.push(year.to_string());
    }
    for opt in [&details.duration, &details.genre] {
        if let Some(value) = opt.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            facts.push(value.to_string());
        }
    }
    for tech in [&details.container_extension, &details.video_codec, &details.audio_codec] {
        if let Some(value) = tech.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            facts.push(value.to_uppercase());
        }
    }
    facts
}

fn render_hero_poster(details: &CatalogDetailsDto, poster_broken: bool, onerror: Callback<Event>) -> Html {
    let poster_url = details.poster.as_deref().map(str::trim).filter(|url| !url.is_empty());
    html! {
        <div class="tp__web-titles-details__poster">
            if let Some(url) = poster_url.filter(|_| !poster_broken) {
                <img src={url.to_string()} alt="" decoding="async" {onerror} />
            } else {
                <div class="tp__web-titles__poster-fallback" aria-hidden="true">
                    <AppIcon name="Movie" />
                </div>
            }
        </div>
    }
}

fn render_details_hero(
    translate: &YewI18n,
    kind: PlayerFavouriteKind,
    details: &CatalogDetailsDto,
    poster_broken: bool,
    on_poster_error: Callback<Event>,
    play_action: Option<HeroPlayAction>,
) -> Html {
    let facts = collect_detail_facts(details);
    let rating = format_rating(details.rating);
    let has_credits = details.director.as_deref().is_some_and(|d| !d.trim().is_empty())
        || details.cast.as_deref().is_some_and(|c| !c.trim().is_empty());

    html! {
        <div class="tp__web-titles-details__hero">
            { render_hero_poster(details, poster_broken, on_poster_error) }
            <div class="tp__web-titles-details__info">
                <h1 class="tp__web-titles-details__title">{ &details.title }</h1>
                if !facts.is_empty() || rating.is_some() {
                    <div class="tp__web-titles__facts-meta">
                        { for facts.iter().map(|fact| html! { <span>{ fact }</span> }) }
                        if let Some(score) = rating {
                            <span class="tp__web-titles__rating">
                                <AppIcon name="Star" />
                                <span>{ score }</span>
                            </span>
                        }
                    </div>
                }
                if let Some(plot) = details.plot.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                    <p class="tp__web-titles-details__plot">{ plot }</p>
                }
                <div class="tp__web-titles-details__actions">
                    if let Some(action) = play_action {
                        <TextButton
                            class="primary tp__web-titles-details__play"
                            name="play-title"
                            icon="Play"
                            title={action.primary_label}
                            onclick={action.on_primary}
                        />
                        if let (Some(label), Some(onclick)) = (action.beginning_label, action.on_beginning) {
                            <TextButton
                                class="tp__web-titles-details__play-beginning"
                                name="play-title-beginning"
                                icon="Refresh"
                                title={label}
                                onclick={onclick}
                            />
                        }
                    }
                    <FavouriteButton {kind} virtual_id={details.virtual_id} />
                </div>
                if has_credits {
                    <dl class="tp__web-titles-details__credits">
                        if let Some(director) = details.director.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                            <div class="tp__web-titles-details__credit">
                                <dt>{ translate.t("LABEL.DIRECTOR") }</dt>
                                <dd>{ director }</dd>
                            </div>
                        }
                        if let Some(cast) = details.cast.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                            <div class="tp__web-titles-details__credit">
                                <dt>{ translate.t("LABEL.CAST") }</dt>
                                <dd>{ cast }</dd>
                            </div>
                        }
                    </dl>
                }
            </div>
        </div>
    }
}

fn render_series_seasons(
    translate: &YewI18n,
    series: &CatalogSeriesDetailsDto,
    active_season: &UseStateHandle<Option<String>>,
    episode_progress: &HashMap<u32, WatchProgressDto>,
    progress_loaded: bool,
    loading: bool,
    on_play: &Callback<PlayRequest>,
) -> Html {
    if series.seasons.is_empty() {
        if loading {
            return html! { <LoadingIndicator loading={true} /> };
        }
        return html! {
            <NoContent
                class="tp__web-titles-details__empty"
                icon="Series"
                text={translate.t("LABEL.WEB_PLAYER_NO_EPISODES")}
            />
        };
    }

    let series_id = series.details.virtual_id;
    // Successor of each episode in listed order, built once from the loaded seasons.
    let successors: HashMap<u32, Option<Rc<PlayRequest>>> =
        episode_play_requests(&series.details.title, series_id, &series.seasons, episode_progress, progress_loaded)
            .into_iter()
            .filter_map(|request| Some((request.virtual_id()?, request.next_episode.clone())))
            .collect();
    // The wide picture fits the frame of an episode, the poster is cut.
    let series_pictures: Rc<Vec<String>> =
        Rc::new(series.details.backdrops.first().into_iter().chain(&series.details.poster).cloned().collect());
    let tabs: Vec<TabItem> = series
        .seasons
        .iter()
        .map(|season| {
            let tab_id = format!("season-{}", season.season);
            let title = translate.t("LABEL.WEB_PLAYER_SEASON_NUMBER").replace("{season}", &season.season.to_string());
            let series_title = series.details.title.clone();
            let children = html! {
                <div class="tp__web-titles-details__episodes">
                    { for season.episodes.iter().map(|ep| {
                        let entry = episode_progress.get(&ep.virtual_id);
                        let progress_percent = entry.and_then(episode_progress_percent);
                        let start_secs = entry.map_or_else(
                            || progress_loaded.then_some(0),
                            |dto| Some(resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched)),
                        );
                        let next_episode = successors.get(&ep.virtual_id).cloned().unwrap_or_default();
                        html! {
                            <EpisodeCard
                                key={ep.virtual_id}
                                series_virtual_id={series_id}
                                series_title={series_title.clone()}
                                episode={ep.clone()}
                                series_pictures={Rc::clone(&series_pictures)}
                                {progress_percent}
                                {start_secs}
                                {next_episode}
                                on_play={on_play.clone()}
                            />
                        }
                    }) }
                </div>
            };
            TabItem {
                id: tab_id,
                title,
                icon: String::new(),
                children,
                active_class: None,
                inactive_class: None,
                badge: Some(season.episodes.len().to_string()),
            }
        })
        .collect();

    let selected = (**active_season).clone().or_else(|| tabs.first().map(|tab| tab.id.clone()));
    let on_tab_change = {
        let active_season = active_season.clone();
        Callback::from(move |id: String| active_season.set(Some(id)))
    };

    html! {
        <div class="tp__web-titles-details__seasons">
            <TabSet
                tabs={Rc::new(tabs)}
                active_tab={selected}
                on_tab_change={Some(on_tab_change)}
            />
        </div>
    }
}

struct DetailBodyArgs<'a> {
    translate: &'a YewI18n,
    kind: TitleKind,
    state: &'a DetailLoadState,
    poster_broken: bool,
    active_season: &'a UseStateHandle<Option<String>>,
    movie_progress: Option<&'a WatchProgressDto>,
    episode_progress: &'a HashMap<u32, WatchProgressDto>,
    progress_loaded: bool,
    on_poster_error: Callback<Event>,
    on_play: &'a Callback<PlayRequest>,
    on_retry: Callback<()>,
    related: Html,
}

fn render_detail_body(args: DetailBodyArgs<'_>) -> Html {
    match args.state {
        DetailLoadState::Loading => html! {
            <div class="tp__web-titles-details__status">
                <LoadingIndicator loading={true} />
            </div>
        },
        DetailLoadState::NotFound => html! {
            <div class="tp__web-titles-details__status">
                <NoContent
                    icon={if args.kind == TitleKind::Movies { "Movie" } else { "Series" }}
                    text={args.translate.t("LABEL.WEB_PLAYER_DETAIL_NOT_FOUND")}
                />
            </div>
        },
        DetailLoadState::Error => html! {
            <div class="tp__web-titles-details__status">
                <NoContent
                    icon="Error"
                    text={args.translate.t("LABEL.WEB_PLAYER_DETAIL_LOAD_FAILED")}
                    action_label={args.translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={args.on_retry}
                />
            </div>
        },
        DetailLoadState::Movie(details) => {
            let resume_secs = args
                .movie_progress
                .map(|dto| resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched))
                .or_else(|| args.progress_loaded.then_some(0));
            let play_action = Some(build_hero_play_action(
                args.translate,
                args.on_play,
                HeroPlayTarget {
                    virtual_id: details.virtual_id,
                    title: details.title.clone(),
                    kind: WatchProgressKind::Movie,
                    series_id: None,
                    resume_secs,
                    next_episode: None,
                },
            ));
            html! {
                <>
                    { render_details_hero(
                        args.translate,
                        PlayerFavouriteKind::Movie,
                        details,
                        args.poster_broken,
                        args.on_poster_error,
                        play_action,
                    ) }
                    { args.related }
                </>
            }
        }
        DetailLoadState::Series(series, loading) => {
            let active_season_num = (**args.active_season)
                .as_deref()
                .and_then(|id| id.strip_prefix("season-"))
                .and_then(|num| num.parse::<u32>().ok());
            let play_action =
                series_hero_episode(&series.seasons, active_season_num, args.episode_progress).map(|(ep, pos)| {
                    let resume_secs = if pos > 0 { Some(pos) } else { args.progress_loaded.then_some(0) };
                    let next_episode = episode_play_requests(
                        &series.details.title,
                        series.details.virtual_id,
                        &series.seasons,
                        args.episode_progress,
                        args.progress_loaded,
                    )
                    .into_iter()
                    .find(|request| request.virtual_id() == Some(ep.virtual_id))
                    .and_then(|request| request.next_episode.clone());
                    build_hero_play_action(
                        args.translate,
                        args.on_play,
                        HeroPlayTarget {
                            virtual_id: ep.virtual_id,
                            title: episode_play_title(&series.details.title, ep),
                            kind: WatchProgressKind::Episode,
                            series_id: Some(series.details.virtual_id),
                            resume_secs,
                            next_episode,
                        },
                    )
                });
            html! {
                <>
                    { render_details_hero(
                        args.translate,
                        PlayerFavouriteKind::Series,
                        &series.details,
                        args.poster_broken,
                        args.on_poster_error,
                        play_action,
                    ) }
                    { render_series_seasons(
                        args.translate,
                        series,
                        args.active_season,
                        args.episode_progress,
                        args.progress_loaded,
                        *loading,
                        args.on_play,
                    ) }
                    { args.related }
                </>
            }
        }
    }
}

async fn load_title_details(
    service: &WebCatalogService,
    kind: TitleKind,
    virtual_id: u32,
    load: bool,
) -> Result<Option<(CatalogDetailsDto, Option<CatalogSeriesDetailsDto>)>, Error> {
    match kind {
        TitleKind::Movies => service.get_movie_details(virtual_id, load).await.map(|opt| opt.map(|dto| (dto, None))),
        TitleKind::Series => service
            .get_series_details(virtual_id, load)
            .await
            .map(|opt| opt.map(|dto| (dto.details.clone(), Some(dto)))),
    }
}

#[hook]
fn use_title_detail_loader(
    props: &TitleDetailsProps,
    service: Rc<WebCatalogService>,
    retry_tick: u64,
    active_season: UseStateHandle<Option<String>>,
    poster_broken: UseStateHandle<bool>,
) -> (UseStateHandle<DetailLoadState>, UseStateHandle<Option<BackdropImage>>) {
    let state = use_state(|| DetailLoadState::Loading);
    let standalone_backdrop =
        use_state(|| props.initial_title.as_ref().and_then(|title| choose_backdrop(&[], title.poster.as_deref())));
    let request_guard = use_mut_ref(RequestGuard::new);

    let initial_poster = props.initial_title.as_ref().and_then(|t| t.poster.clone());
    let on_backdrop = props.on_backdrop.clone();
    let on_cache_details = props.on_cache_details.clone();
    let state_handle = state.clone();
    let standalone_handle = standalone_backdrop.clone();
    use_effect_with((props.kind, props.virtual_id, retry_tick), move |(kind, virtual_id, _)| {
        let (kind, virtual_id) = (*kind, *virtual_id);
        let gen = request_guard.borrow_mut().begin();
        state_handle.set(DetailLoadState::Loading);
        active_season.set(None);
        poster_broken.set(false);
        let initial_bg = choose_backdrop(&[], initial_poster.as_deref());
        if let Some(cb) = &on_backdrop {
            if initial_bg.is_some() {
                cb.emit(initial_bg);
            }
        } else {
            standalone_handle.set(initial_bg);
        }

        let closing = request_guard.clone();
        spawn_local(async move {
            // What is stored shows at once; asking the provider for the rest may take long.
            let mut shown: Option<(CatalogDetailsDto, Option<CatalogSeriesDetailsDto>)> = None;
            let mut poster = None;
            for load in [false, true] {
                let result = load_title_details(&service, kind, virtual_id, load).await;
                if !request_guard.borrow().is_current(gen) {
                    return;
                }
                let (details, series) = match (result, shown.take()) {
                    (Ok(Some(answer)), _) => answer,
                    (Ok(None) | Err(Error::NotFound), _) => return state_handle.set(DetailLoadState::NotFound),
                    // A series without episodes has nothing to offer but another try.
                    (Err(_), Some((details, series)))
                        if series.as_ref().is_none_or(|series| !series.seasons.is_empty()) =>
                    {
                        (details, series)
                    }
                    (Err(_), _) => return state_handle.set(DetailLoadState::Error),
                };
                // Another poster than the stored one gets its own try.
                if load && poster != details.poster {
                    poster_broken.set(false);
                }
                poster.clone_from(&details.poster);
                let complete = load || series.as_ref().is_some_and(|series| series.episodes_loaded);
                let cached = CachedTitleDetails::from_dto(&details, initial_poster.as_deref());
                if let Some(cb) = &on_backdrop {
                    cb.emit(cached.backdrop.clone());
                } else {
                    standalone_handle.set(cached.backdrop.clone());
                }
                if let Some(cache_cb) = on_cache_details.as_ref().filter(|_| complete) {
                    cache_cb.emit((kind, virtual_id, cached));
                }
                state_handle.set(match series.clone() {
                    Some(series) => DetailLoadState::Series(series, !complete),
                    None => DetailLoadState::Movie(details.clone()),
                });
                if complete {
                    return;
                }
                shown = Some((details, series));
            }
        });
        // A closed page takes no late answer.
        move || {
            closing.borrow_mut().begin();
        }
    });

    (state, standalone_backdrop)
}

/// The genre of the details currently shown for `virtual_id`, trimmed and empty when there is
/// none; `None` until the details are there. A genre that appears first with the provider pass
/// changes this key, so the related row loads once more; an unchanged genre does not.
fn shown_genre(state: &DetailLoadState, virtual_id: u32) -> Option<String> {
    let details = match state {
        DetailLoadState::Movie(details) => Some(details),
        DetailLoadState::Series(series, _) => Some(&series.details),
        _ => None,
    }?;
    (details.virtual_id == virtual_id).then(|| details.genre.as_deref().unwrap_or_default().trim().to_string())
}

#[hook]
fn use_related_loader(
    kind: TitleKind,
    virtual_id: u32,
    genre_key: Option<String>,
    service: Rc<WebCatalogService>,
) -> UseStateHandle<Rc<Vec<Rc<CatalogTitleDto>>>> {
    let related = use_state(|| Rc::new(Vec::<Rc<CatalogTitleDto>>::new()));
    let guard = use_mut_ref(RequestGuard::new);
    let shown_title = use_mut_ref(|| None::<(TitleKind, u32)>);
    let handle = related.clone();
    let closing = guard.clone();
    use_effect_with((kind, virtual_id, genre_key), move |(kind, virtual_id, genre)| {
        let (kind, virtual_id) = (*kind, *virtual_id);
        let generation = guard.borrow_mut().begin();
        // The row of the same title stays until its new answer is there.
        if shown_title.borrow_mut().replace((kind, virtual_id)) != Some((kind, virtual_id)) {
            handle.set(Rc::default());
        }
        if genre.is_some() {
            spawn_local(async move {
                let result = service.get_related(kind, virtual_id).await;
                if !guard.borrow().is_current(generation) {
                    return;
                }
                // An empty answer or a failure simply leaves the row out.
                if let Ok(Some(items)) = result {
                    handle.set(Rc::new(items.into_iter().map(Rc::new).collect()));
                }
            });
        }
        // A title that was left takes no late answer.
        move || {
            closing.borrow_mut().begin();
        }
    });
    related
}

/// Notes a user without the right to save positions; every other error leaves them unknown.
fn forbidden(gate: &WebProgressGate, err: &Error) -> bool {
    let forbidden = is_forbidden_error(err);
    if forbidden {
        gate.mark_forbidden();
    }
    forbidden
}

struct ProgressLoaderOut {
    movie: Option<WatchProgressDto>,
    episodes: Rc<HashMap<u32, WatchProgressDto>>,
    /// A title without an entry was never watched.
    loaded: bool,
}

#[hook]
fn use_title_progress_loader(
    kind: TitleKind,
    virtual_id: u32,
    refresh_key: (u64, u64),
    service: Rc<WebProgressService>,
    gate: WebProgressGate,
) -> ProgressLoaderOut {
    let movie = use_state(|| None::<WatchProgressDto>);
    let episodes = use_state(|| Rc::new(HashMap::<u32, WatchProgressDto>::new()));
    let loaded = use_state(|| false);
    let guard = use_mut_ref(RequestGuard::new);

    let (movie_h, episodes_h, loaded_h) = (movie.clone(), episodes.clone(), loaded.clone());
    use_effect_with((kind, virtual_id, refresh_key.0, refresh_key.1), move |(kind, virtual_id, _, _)| {
        let (kind, virtual_id) = (*kind, *virtual_id);
        let gen = guard.borrow_mut().begin();
        movie_h.set(None);
        episodes_h.set(Rc::default());
        if gate.is_forbidden() {
            loaded_h.set(true);
        } else {
            loaded_h.set(false);
            let (guard, gate, service) = (guard.clone(), gate.clone(), Rc::clone(&service));
            let (movie_h, episodes_h, loaded_h) = (movie_h.clone(), episodes_h.clone(), loaded_h.clone());
            spawn_local(async move {
                // Until then the player asks for the position itself.
                gate.when_saves_done().await;
                if !guard.borrow().is_current(gen) {
                    return;
                }
                // Only a full answer proves that nothing is stored. Without one the player asks again at the start.
                let complete = match kind {
                    TitleKind::Movies => {
                        let res = service.get_one(WatchProgressKind::Movie, virtual_id).await;
                        if !guard.borrow().is_current(gen) {
                            return;
                        }
                        match res {
                            Ok(dto) => {
                                movie_h.set(dto);
                                true
                            }
                            Err(err) => forbidden(&gate, &err),
                        }
                    }
                    TitleKind::Series => {
                        let res = service.list(Some(WatchProgressKind::Episode), PROGRESS_LIST_LIMIT).await;
                        if !guard.borrow().is_current(gen) {
                            return;
                        }
                        match res {
                            Ok(items) => {
                                let complete = progress_list_complete(items.len());
                                let map = items
                                    .into_iter()
                                    .filter(|item| item.series_id.is_none_or(|sid| sid == virtual_id))
                                    .map(|item| (item.item_id, item))
                                    .collect::<HashMap<u32, WatchProgressDto>>();
                                episodes_h.set(Rc::new(map));
                                complete
                            }
                            Err(err) => forbidden(&gate, &err),
                        }
                    }
                };
                loaded_h.set(complete);
            });
        }
        || ()
    });

    ProgressLoaderOut { movie: (*movie).clone(), episodes: Rc::clone(&episodes), loaded: *loaded }
}

/// Full details view for one movie or series, requesting missing provider details with `load=true`.
#[component]
pub fn TitleDetails(props: &TitleDetailsProps) -> Html {
    let translate = use_translation();
    let service = use_memo((), |()| Rc::new(WebCatalogService::new()));
    let progress_service = use_memo((), |()| Rc::new(WebProgressService::new()));
    let fallback_gate = use_memo((), |()| WebProgressGate::default());
    let progress_gate = use_context::<WebProgressGate>().unwrap_or_else(|| (*fallback_gate).clone());
    let retry_tick = use_state(|| 0u64);
    let active_season = use_state(|| None::<String>);
    let poster_broken = use_state(|| false);
    let (state, standalone_backdrop) =
        use_title_detail_loader(props, Rc::clone(&service), *retry_tick, active_season.clone(), poster_broken.clone());
    let progress = use_title_progress_loader(
        props.kind,
        props.virtual_id,
        (*retry_tick, props.progress_refresh_tick),
        Rc::clone(&progress_service),
        progress_gate,
    );
    let related_items =
        use_related_loader(props.kind, props.virtual_id, shown_genre(&state, props.virtual_id), Rc::clone(&service));
    let related_entries = use_memo((props.kind, (*related_items).clone()), |(kind, items)| {
        Rc::new(items.iter().map(|item| Rc::new(catalog_entry(*kind, item))).collect::<Vec<_>>())
    });
    let related_mirror = use_mut_ref(|| Rc::new(Vec::<Rc<CatalogTitleDto>>::new()));
    *related_mirror.borrow_mut() = (*related_items).clone();
    let on_activate = {
        let mirror = related_mirror.clone();
        let on_open_title = props.on_open_title.clone();
        use_callback(on_open_title.clone(), move |action: HomeAction, _| {
            if let (Some(open), HomeAction::OpenTitle { virtual_id, .. }) = (&on_open_title, &action) {
                if let Some(item) = mirror.borrow().iter().find(|item| item.virtual_id == *virtual_id) {
                    open.emit(Rc::clone(item));
                }
            }
        })
    };
    let is_rtl = use_active_locale().dir == "rtl";
    let related_row = if props.on_open_title.is_some() && !related_entries.is_empty() {
        html! {
            <HomeRow
                key="related"
                heading={translate.t("LABEL.WEB_PLAYER_MORE_LIKE_THIS")}
                status={RowStatus::Loaded(related_entries.len())}
                items={(*related_entries).clone()}
                {is_rtl}
                on_activate={on_activate.clone()}
            />
        }
    } else {
        Html::default()
    };

    {
        let (on_back, covered) = (props.on_back.clone(), props.covered);
        use_key_down(props.covered, move |event: &KeyboardEvent| {
            if !covered && event.key() == "Escape" && !event.default_prevented() {
                event.prevent_default();
                on_back.emit(());
            }
        });
    }

    let handle_back = {
        let on_back = props.on_back.clone();
        Callback::from(move |_: String| on_back.emit(()))
    };
    let handle_retry = {
        let retry_tick = retry_tick.clone();
        Callback::from(move |()| retry_tick.set((*retry_tick).wrapping_add(1)))
    };
    let handle_poster_error = {
        let poster_broken = poster_broken.clone();
        Callback::from(move |_: Event| poster_broken.set(true))
    };

    let body = render_detail_body(DetailBodyArgs {
        translate: &translate,
        kind: props.kind,
        state: &state,
        poster_broken: *poster_broken,
        active_season: &active_season,
        movie_progress: progress.movie.as_ref(),
        episode_progress: &progress.episodes,
        progress_loaded: progress.loaded,
        on_poster_error: handle_poster_error,
        on_play: &props.on_play,
        on_retry: handle_retry,
        related: related_row,
    });

    let content = html! {
        <div class="tp__web-titles-details">
            <div class="tp__web-titles-details__topbar">
                <TextButton
                    class="tp__web-titles-details__back"
                    name="back-to-titles"
                    icon="Back"
                    title={translate.t("LABEL.BACK")}
                    onclick={handle_back}
                />
            </div>
            { body }
        </div>
    };

    if props.on_backdrop.is_some() {
        content
    } else {
        let fallback_poster = props.initial_title.as_ref().and_then(|title| title.poster.clone());
        html! {
            <div class="tp__web-titles">
                <BackdropStage image={(*standalone_backdrop).clone()} {fallback_poster} detail_mode={true} />
                <div class="tp__web-titles__foreground">
                    { content }
                </div>
            </div>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_episode_without_a_working_picture_shows_the_series() {
        let series = ["/wide".to_string(), "/poster".to_string()];
        assert_eq!(episode_picture(Some("/still"), &series, 0), Some("/still"));
        assert_eq!(episode_picture(Some("/still"), &series, 1), Some("/wide"));
        assert_eq!(episode_picture(Some(" "), &series, 0), Some("/wide"));
        assert_eq!(episode_picture(None, &series, 1), Some("/poster"));
        assert_eq!(episode_picture(None, &series, 2), None);
    }

    #[test]
    fn a_repeated_picture_address_counts_once() {
        let series = ["/wide".to_string(), "/wide".to_string(), "/poster".to_string(), "/wide".to_string()];
        assert_eq!(episode_picture(Some("/wide"), &series, 0), Some("/wide"));
        assert_eq!(episode_picture(Some("/wide"), &series, 1), Some("/poster"), "the same address is not tried twice");
        assert_eq!(episode_picture(Some("/wide"), &series, 2), None);
        assert_eq!(episode_picture(Some(" /wide "), &series, 1), Some("/poster"), "blanks do not hide a repeat");
        assert_eq!(episode_picture(None, &series, 1), Some("/poster"));
        assert_eq!(episode_picture(None, &series, 2), None);
    }

    #[test]
    fn shown_genre_only_counts_for_the_shown_title() {
        let mut details =
            CatalogDetailsDto { virtual_id: 7, genre: Some(" Drama ".into()), ..CatalogDetailsDto::default() };
        assert_eq!(shown_genre(&DetailLoadState::Movie(details.clone()), 7).as_deref(), Some("Drama"));
        assert_eq!(shown_genre(&DetailLoadState::Movie(details.clone()), 8), None);
        details.genre = Some("  ".into());
        assert_eq!(shown_genre(&DetailLoadState::Movie(details), 7).as_deref(), Some(""));
        assert_eq!(shown_genre(&DetailLoadState::Loading, 7), None);
        assert_eq!(shown_genre(&DetailLoadState::NotFound, 7), None);
    }

    #[test]
    fn only_a_refused_read_counts_as_an_answer() {
        let gate = WebProgressGate::default();
        assert!(!forbidden(&gate, &Error::NotFound));
        assert!(!gate.is_forbidden());
        assert!(forbidden(&gate, &Error::Forbidden(String::new())));
        assert!(gate.is_forbidden());
    }
}
