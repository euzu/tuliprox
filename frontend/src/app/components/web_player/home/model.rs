use super::super::{
    progress::{progress_percent_clamped, PlayProgressTarget},
    recordings::model::{
        channel_label, headline, partition_recordings, recording_play_request, recording_progress_percent,
        RecordingFilter, RecordingProgressState,
    },
    sports::LiveSportCard,
    titles::{PlayRequest, RequestGuard},
};
use crate::{error::Error, services::TitleKind};
use shared::model::{
    CatalogTitleDto, ContinueWatchingItemDto, MeSearchDto, PlayerFavouriteItemDto, PlayerFavouriteKind,
    RecordingTaskDto, SearchChannelDto, UserLiveGuideChannelDto, UserLiveGuideProgrammeDto, WatchProgressDto,
    WatchProgressKind,
};
use std::{collections::HashMap, rc::Rc};
use yew::Reducible;

/// Shortest trimmed query the unified search accepts.
pub const SEARCH_MIN_CHARS: usize = 2;

/// Time in the background after which the watched rows are read again.
pub const REFRESH_AFTER_AWAY_MS: f64 = 30_000.0;

/// The rows a return from `away_ms` in the background reads again. The watch-progress
/// gate holds back only Continue watching; Live sports refreshes on its own right.
pub fn refresh_kinds_after_away(away_ms: f64, watch_forbidden: bool, sports_available: bool) -> Vec<HomeRowKind> {
    if away_ms < REFRESH_AFTER_AWAY_MS {
        return Vec::new();
    }
    let mut kinds = Vec::new();
    if !watch_forbidden {
        kinds.push(HomeRowKind::ContinueWatching);
    }
    if sports_available {
        kinds.push(HomeRowKind::LiveSports);
    }
    kinds
}

/// One home row, in the order the page shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeRowKind {
    ContinueWatching,
    Favourites,
    OnNow,
    LiveSports,
    NewestMovies,
    NewestSeries,
    Recordings,
}

impl HomeRowKind {
    pub const ORDER: [Self; 7] = [
        Self::ContinueWatching,
        Self::Favourites,
        Self::OnNow,
        Self::LiveSports,
        Self::NewestMovies,
        Self::NewestSeries,
        Self::Recordings,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::ContinueWatching => 0,
            Self::Favourites => 1,
            Self::OnNow => 2,
            Self::LiveSports => 3,
            Self::NewestMovies => 4,
            Self::NewestSeries => 5,
            Self::Recordings => 6,
        }
    }

    pub const fn title_key(self) -> &'static str {
        match self {
            Self::ContinueWatching => "LABEL.WEB_PLAYER_HOME_CONTINUE",
            Self::Favourites => "LABEL.WEB_PLAYER_HOME_FAVOURITES",
            Self::OnNow => "LABEL.WEB_PLAYER_HOME_ON_NOW",
            Self::LiveSports => "LABEL.WEB_PLAYER_HOME_LIVE_SPORTS",
            Self::NewestMovies => "LABEL.WEB_PLAYER_HOME_NEWEST_MOVIES",
            Self::NewestSeries => "LABEL.WEB_PLAYER_HOME_NEWEST_SERIES",
            Self::Recordings => "LABEL.WEB_PLAYER_RECORDINGS",
        }
    }
}

/// One generation guard per row. A newer load makes older answers of its own row stale, the others stay current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HomeRowGuards {
    guards: [RequestGuard; 7],
}

impl HomeRowGuards {
    /// Begins a load of `kind` and returns the generation its answer belongs to.
    pub fn begin(&mut self, kind: HomeRowKind) -> u64 { self.guards[kind.index()].begin() }

    /// Whether `generation` still belongs to the newest load of `kind`.
    pub const fn is_current(&self, kind: HomeRowKind, generation: u64) -> bool {
        self.guards[kind.index()].is_current(generation)
    }

    /// Makes every open answer stale.
    pub fn invalidate_all(&mut self) {
        for kind in HomeRowKind::ORDER {
            self.begin(kind);
        }
    }
}

/// Loading state of one row. `Hidden` is for rows the user may not see:
/// continue watching without the progress right, recordings without the feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Loading,
    Loaded(usize),
    Failed,
    Hidden,
}

/// Channels with their programmes up to `until`, in unix seconds.
#[derive(Debug, PartialEq)]
pub struct OnNowGuide {
    pub channels: Vec<UserLiveGuideChannelDto>,
    pub until: i64,
}

/// One shelf: its heading, its status and the cards it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfRow {
    pub title_key: &'static str,
    pub status: RowStatus,
    pub items: Rc<Vec<Rc<HomeCardEntry>>>,
    /// What the cards of the on-now row are made of.
    pub guide: Option<Rc<OnNowGuide>>,
}

impl ShelfRow {
    pub fn loaded(title_key: &'static str, items: Rc<Vec<Rc<HomeCardEntry>>>) -> Self {
        Self { title_key, status: RowStatus::Loaded(items.len()), items, guide: None }
    }

    /// The programmes of `guide` that run at `now`.
    pub fn on_now(guide: Rc<OnNowGuide>, now: i64) -> Self {
        let entries = guide.channels.iter().filter_map(|channel| on_now_entry(channel, now)).map(Rc::new).collect();
        Self { guide: Some(guide), ..Self::loaded(HomeRowKind::OnNow.title_key(), Rc::new(entries)) }
    }

    /// A kept guide after a failed refresh: programmes that still run keep their line, every other channel
    /// shows plainly, so the row stays until the next beat reads the guide again.
    pub fn on_now_kept(guide: Rc<OnNowGuide>, now: i64) -> Self {
        let entries = guide
            .channels
            .iter()
            .map(|channel| on_now_entry(channel, now).unwrap_or_else(|| channel_entry(channel)))
            .map(Rc::new)
            .collect();
        Self { guide: Some(guide), ..Self::loaded(HomeRowKind::OnNow.title_key(), Rc::new(entries)) }
    }

    pub fn empty(kind: HomeRowKind, status: RowStatus) -> Self {
        Self { title_key: kind.title_key(), status, items: Rc::default(), guide: None }
    }
}

/// The home shelves by kind, each loaded on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct HomePageState {
    rows: [ShelfRow; 7],
}

impl Default for HomePageState {
    fn default() -> Self {
        Self {
            rows: HomeRowKind::ORDER.map(|kind| {
                // Live sports only ever loads with the sports capability; without it the row stays hidden.
                let status = if kind == HomeRowKind::LiveSports { RowStatus::Hidden } else { RowStatus::Loading };
                ShelfRow::empty(kind, status)
            }),
        }
    }
}

impl HomePageState {
    pub fn row(&self, kind: HomeRowKind) -> &ShelfRow { &self.rows[kind.index()] }

    pub fn row_mut(&mut self, kind: HomeRowKind) -> &mut ShelfRow { &mut self.rows[kind.index()] }

    /// Rows worth a place on the page, in page order. Empty and hidden rows stay out.
    pub fn visible_rows(&self) -> Vec<HomeRowKind> {
        HomeRowKind::ORDER
            .into_iter()
            .filter(|kind| match self.row(*kind).status {
                RowStatus::Loading | RowStatus::Failed => true,
                RowStatus::Loaded(0) | RowStatus::Hidden => false,
                RowStatus::Loaded(_) => true,
            })
            .collect()
    }

    /// True when every row has settled empty or hidden: nothing is left to show but the empty note.
    pub fn shows_empty_state(&self) -> bool {
        HomeRowKind::ORDER
            .into_iter()
            .all(|kind| matches!(self.row(kind).status, RowStatus::Loaded(0) | RowStatus::Hidden))
    }
}

/// Whether an error is the `403` that hides the continue watching row.
pub fn is_forbidden_error(error: &Error) -> bool { matches!(error, Error::Forbidden(_)) }

/// What activating a home card does.
/// The new state of one row. The rows load at the same time, so each change applies to the newest page state.
pub enum RowUpdate {
    Set(HomeRowKind, ShelfRow),
    /// Nothing came back. A row that shows something keeps it, one that still waits offers to try again.
    NoAnswer(HomeRowKind),
}

impl Reducible for HomePageState {
    type Action = RowUpdate;

    fn reduce(self: Rc<Self>, update: RowUpdate) -> Rc<Self> {
        let (kind, row) = match update {
            RowUpdate::Set(kind, row) => (kind, row),
            RowUpdate::NoAnswer(kind) if self.row(kind).status == RowStatus::Loading => {
                (kind, ShelfRow::empty(kind, RowStatus::Failed))
            }
            RowUpdate::NoAnswer(_) => return self,
        };
        let mut next = (*self).clone();
        *next.row_mut(kind) = row;
        Rc::new(next)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeAction {
    /// Open the details of this movie or series on its catalog tab.
    OpenTitle { kind: TitleKind, virtual_id: u32 },
    /// Play at once.
    Play(PlayRequest),
}

pub fn action_for_favourite(item: &PlayerFavouriteItemDto) -> HomeAction {
    match item.kind {
        PlayerFavouriteKind::Live => HomeAction::Play(PlayRequest::new(item.virtual_id, item.name.clone(), None)),
        PlayerFavouriteKind::Movie => HomeAction::OpenTitle { kind: TitleKind::Movies, virtual_id: item.virtual_id },
        PlayerFavouriteKind::Series => HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id: item.virtual_id },
    }
}

/// Titles from continue watching play at once.
pub fn action_for_continue(item: &ContinueWatchingItemDto) -> HomeAction {
    let progress = Some(PlayProgressTarget {
        kind: item.kind,
        item_id: item.virtual_id,
        series_id: (item.kind == WatchProgressKind::Episode).then_some(item.series_virtual_id).flatten(),
        start_secs: Some(item.position_secs),
    });
    HomeAction::Play(match &item.recording_id {
        Some(id) => PlayRequest::recording(id.clone(), item.name.clone(), progress),
        None => PlayRequest::new(item.virtual_id, item.name.clone(), progress),
    })
}

pub fn action_for_catalog(kind: TitleKind, item: &CatalogTitleDto) -> HomeAction {
    HomeAction::OpenTitle { kind, virtual_id: item.virtual_id }
}

pub fn action_for_search_channel(item: &SearchChannelDto) -> HomeAction {
    HomeAction::Play(PlayRequest::new(item.virtual_id, item.name.clone(), None))
}

/// Watched share of a continue watching item in percent, clamped to `100`.
pub fn progress_percent(position_secs: u32, duration_secs: Option<u32>) -> Option<u32> {
    progress_percent_clamped(position_secs, duration_secs)
}

/// What a home card shows. Landscape cards carry a logo or still, portrait cards a poster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeCardData {
    pub title: String,
    pub subtitle: Option<String>,
    pub image_url: Option<String>,
    pub landscape: bool,
    pub channel: bool,
    pub progress_percent: Option<u32>,
}

fn image_from(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn image_from_option(text: Option<&str>) -> Option<String> { text.and_then(image_from) }

impl HomeCardData {
    pub fn from_catalog_title(item: &CatalogTitleDto) -> Self {
        Self {
            title: item.title.clone(),
            subtitle: None,
            image_url: image_from_option(item.poster.as_deref()),
            landscape: false,
            channel: false,
            progress_percent: None,
        }
    }

    pub fn from_favourite(item: &PlayerFavouriteItemDto) -> Self {
        Self {
            title: item.name.clone(),
            subtitle: None,
            image_url: image_from(&item.logo),
            landscape: item.kind == PlayerFavouriteKind::Live,
            channel: item.kind == PlayerFavouriteKind::Live,
            progress_percent: None,
        }
    }

    pub fn from_continue(item: &ContinueWatchingItemDto) -> Self {
        Self {
            title: item.name.clone(),
            subtitle: None,
            image_url: image_from(&item.logo),
            landscape: true,
            channel: false,
            progress_percent: progress_percent(item.position_secs, item.duration_secs),
        }
    }

    pub fn from_search_channel(item: &SearchChannelDto) -> Self {
        Self {
            title: item.name.clone(),
            subtitle: None,
            image_url: image_from_option(item.logo.as_deref()),
            landscape: true,
            channel: true,
            progress_percent: None,
        }
    }

    pub fn from_on_now(channel: &UserLiveGuideChannelDto, programme: &UserLiveGuideProgrammeDto, now: i64) -> Self {
        Self {
            title: programme.title.trim().to_string(),
            subtitle: image_from(&channel.name),
            image_url: image_from(&channel.logo),
            landscape: true,
            channel: true,
            progress_percent: programme_progress_percent(now, programme.start_ts, programme.stop_ts),
        }
    }

    /// A channel without a programme line.
    pub fn from_channel(channel: &UserLiveGuideChannelDto) -> Self {
        Self {
            title: channel.name.clone(),
            subtitle: None,
            image_url: image_from(&channel.logo),
            landscape: true,
            channel: true,
            progress_percent: None,
        }
    }

    /// One live sport: home against away as the title, the score below it.
    pub fn from_live_sport(card: &LiveSportCard) -> Self {
        Self {
            title: card.title.clone(),
            subtitle: card.subtitle.clone(),
            image_url: card.image_url.clone(),
            landscape: true,
            channel: true,
            progress_percent: None,
        }
    }

    pub fn from_recording(task: &RecordingTaskDto, dto: Option<&WatchProgressDto>) -> Self {
        Self {
            title: headline(task),
            subtitle: channel_label(task),
            image_url: None,
            landscape: true,
            channel: false,
            progress_percent: dto.and_then(recording_progress_percent),
        }
    }
}

/// The programme running at `now`: started, not yet ended. A programme that
/// ends exactly at `now` is over, one that begins exactly at `now` has begun.
pub fn running_programme(programmes: &[UserLiveGuideProgrammeDto], now: i64) -> Option<&UserLiveGuideProgrammeDto> {
    programmes.iter().find(|programme| programme.start_ts <= now && now < programme.stop_ts)
}

/// Share of a programme that has passed at `now`, in percent clamped to `100`.
/// `None` for a window that does not run forward.
pub fn programme_progress_percent(now: i64, start: i64, stop: i64) -> Option<u32> {
    let span = stop.checked_sub(start).filter(|span| *span > 0)?;
    u32::try_from((now.clamp(start, stop) - start).saturating_mul(100) / span).ok()
}

/// One home card: what it shows and what activating it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeCardEntry {
    pub data: Rc<HomeCardData>,
    pub action: HomeAction,
}

impl HomeCardEntry {
    fn new(data: HomeCardData, action: HomeAction) -> Self { Self { data: Rc::new(data), action } }
}

pub fn favourite_entry(item: &PlayerFavouriteItemDto) -> HomeCardEntry {
    HomeCardEntry::new(HomeCardData::from_favourite(item), action_for_favourite(item))
}

pub fn continue_entry(item: &ContinueWatchingItemDto) -> HomeCardEntry {
    HomeCardEntry::new(HomeCardData::from_continue(item), action_for_continue(item))
}

pub fn catalog_entry(kind: TitleKind, item: &CatalogTitleDto) -> HomeCardEntry {
    HomeCardEntry::new(HomeCardData::from_catalog_title(item), action_for_catalog(kind, item))
}

pub fn search_channel_entry(item: &SearchChannelDto) -> HomeCardEntry {
    HomeCardEntry::new(HomeCardData::from_search_channel(item), action_for_search_channel(item))
}

/// Playing `channel` at once.
fn play_channel(channel: &UserLiveGuideChannelDto) -> HomeAction {
    HomeAction::Play(PlayRequest::new(channel.virtual_id, channel.name.clone(), None))
}

/// One plain channel card, without a programme line.
pub fn channel_entry(channel: &UserLiveGuideChannelDto) -> HomeCardEntry {
    HomeCardEntry::new(HomeCardData::from_channel(channel), play_channel(channel))
}

/// One live sport card: starts the first channel that shows the event.
pub fn live_sport_entry(card: &LiveSportCard) -> HomeCardEntry {
    let action = HomeAction::Play(PlayRequest::new(card.virtual_id, card.channel_name.clone(), None));
    HomeCardEntry::new(HomeCardData::from_live_sport(card), action)
}

/// One on-now card, or `None` when no programme runs on the channel at `now`
/// or the running programme has no title to show.
pub fn on_now_entry(channel: &UserLiveGuideChannelDto, now: i64) -> Option<HomeCardEntry> {
    let programme = running_programme(&channel.programmes, now)?;
    if programme.title.trim().is_empty() {
        return None;
    }
    Some(HomeCardEntry::new(HomeCardData::from_on_now(channel, programme, now), play_channel(channel)))
}

/// One recording card: the same play request the recordings page sends.
pub fn recording_entry(
    task: &RecordingTaskDto,
    dto: Option<&WatchProgressDto>,
    state: RecordingProgressState,
) -> HomeCardEntry {
    let action = HomeAction::Play(recording_play_request(task, dto, state, false));
    HomeCardEntry::new(HomeCardData::from_recording(task, dto), action)
}

/// The newest finished recordings, at most `limit`, each with the watch
/// position the recordings page would resume from.
pub fn newest_recording_entries(
    tasks: &[Rc<RecordingTaskDto>],
    progress: &HashMap<u32, Rc<WatchProgressDto>>,
    state: RecordingProgressState,
    limit: usize,
) -> Rc<Vec<Rc<HomeCardEntry>>> {
    let sections = partition_recordings(tasks, RecordingFilter::All, "");
    Rc::new(
        sections
            .finished
            .iter()
            .take(limit)
            .map(|task| {
                let dto = task.vod_id.and_then(|id| progress.get(&id)).map(Rc::as_ref);
                Rc::new(recording_entry(task, dto, state))
            })
            .collect(),
    )
}

/// Trimmed query worth a unified search, or `None` below the minimum length.
pub fn active_search_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (trimmed.chars().count() >= SEARCH_MIN_CHARS).then(|| trimmed.to_string())
}

/// The three sections of a unified search answer, as home cards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResultCards {
    pub channels: Rc<Vec<Rc<HomeCardEntry>>>,
    pub movies: Rc<Vec<Rc<HomeCardEntry>>>,
    pub series: Rc<Vec<Rc<HomeCardEntry>>>,
}

pub fn search_result_cards(result: &MeSearchDto) -> SearchResultCards {
    SearchResultCards {
        channels: Rc::new(result.live.iter().map(|item| Rc::new(search_channel_entry(item))).collect()),
        movies: Rc::new(result.movies.iter().map(|item| Rc::new(catalog_entry(TitleKind::Movies, item))).collect()),
        series: Rc::new(result.series.iter().map(|item| Rc::new(catalog_entry(TitleKind::Series, item))).collect()),
    }
}

/// One section of the search results, in the order the page shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSectionKind {
    Channels,
    Movies,
    Series,
}

impl SearchSectionKind {
    pub const ORDER: [Self; 3] = [Self::Channels, Self::Movies, Self::Series];

    pub const fn title_key(self) -> &'static str {
        match self {
            Self::Channels => "LABEL.WEB_PLAYER_HOME_CHANNELS",
            Self::Movies => "LABEL.WEB_PLAYER_MOVIES",
            Self::Series => "LABEL.WEB_PLAYER_SERIES",
        }
    }
}

/// Non-empty search sections, in page order.
pub fn search_sections(cards: &SearchResultCards) -> Vec<SearchSectionKind> {
    SearchSectionKind::ORDER
        .into_iter()
        .filter(|kind| {
            let items = match kind {
                SearchSectionKind::Channels => &cards.channels,
                SearchSectionKind::Movies => &cards.movies,
                SearchSectionKind::Series => &cards.series,
            };
            !items.is_empty()
        })
        .collect()
}

pub fn search_has_results(cards: &SearchResultCards) -> bool { !search_sections(cards).is_empty() }

/// Unified search state. A late answer of an older text never replaces a newer one.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeSearchState {
    guard: RequestGuard,
    pub query: Option<String>,
    pub result: Option<Rc<SearchResultCards>>,
    pub loading: bool,
    pub failed: bool,
}

impl Default for HomeSearchState {
    fn default() -> Self {
        Self { guard: RequestGuard::new(), query: None, result: None, loading: false, failed: false }
    }
}

impl HomeSearchState {
    /// Starts a new search text. Returns the generation to fetch for, or `None` to show the rows again.
    pub fn begin(&mut self, raw: &str) -> Option<u64> {
        let generation = self.guard.begin();
        if let Some(query) = active_search_query(raw) {
            self.query = Some(query);
            self.result = None;
            self.loading = true;
            self.failed = false;
            Some(generation)
        } else {
            self.query = None;
            self.result = None;
            self.loading = false;
            self.failed = false;
            None
        }
    }

    /// Applies a finished search. Returns `false` when the answer belongs to an older text.
    pub fn finish(&mut self, generation: u64, result: Option<Rc<SearchResultCards>>) -> bool {
        if !self.guard.is_current(generation) {
            return false;
        }
        match result {
            Some(cards) => {
                self.result = Some(cards);
                self.failed = false;
            }
            None => {
                self.failed = true;
            }
        }
        self.loading = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        action_for_catalog, action_for_continue, action_for_favourite, action_for_search_channel, active_search_query,
        continue_entry, favourite_entry, is_forbidden_error, newest_recording_entries, on_now_entry,
        programme_progress_percent, progress_percent, refresh_kinds_after_away, running_programme, search_has_results,
        search_result_cards, search_sections, HomeAction, HomePageState, HomeRowGuards, HomeRowKind, HomeSearchState,
        RowStatus, RowUpdate, ShelfRow,
    };
    use crate::{error::Error, services::TitleKind};
    use shared::model::{
        CatalogTitleDto, ContinueWatchingItemDto, MeSearchDto, PlayerFavouriteItemDto, PlayerFavouriteKind,
        RecordingAllowedActions, RecordingKind, RecordingTaskDto, RecordingVisibility, SearchChannelDto,
        TaskPriorityDto, TransferStatusDto, UserLiveGuideChannelDto, UserLiveGuideProgrammeDto, WatchProgressDto,
        WatchProgressKind,
    };
    use std::{collections::HashMap, rc::Rc};
    use yew::Reducible;

    #[test]
    fn a_missing_answer_only_ends_a_row_that_still_waits() {
        const KIND: HomeRowKind = HomeRowKind::ContinueWatching;
        for (before, after) in [
            (RowStatus::Loading, RowStatus::Failed),
            (RowStatus::Hidden, RowStatus::Hidden),
            (RowStatus::Failed, RowStatus::Failed),
        ] {
            let page = Rc::new(HomePageState::default()).reduce(RowUpdate::Set(KIND, ShelfRow::empty(KIND, before)));
            assert_eq!(page.reduce(RowUpdate::NoAnswer(KIND)).row(KIND).status, after);
        }
    }

    #[test]
    fn rows_that_load_at_the_same_time_keep_each_other() {
        let page = HomeRowKind::ORDER.into_iter().fold(Rc::new(HomePageState::default()), |page, kind| {
            assert!(!page.shows_empty_state());
            page.reduce(RowUpdate::Set(kind, ShelfRow::loaded(kind.title_key(), Rc::default())))
        });
        assert!(page.shows_empty_state());
    }

    fn title(virtual_id: u32) -> CatalogTitleDto {
        CatalogTitleDto {
            virtual_id,
            title: format!("Title {virtual_id}"),
            group: "Drama".to_string(),
            poster: Some(format!("https://img.example/{virtual_id}.jpg")),
            rating: None,
            year: None,
            added: None,
        }
    }

    fn favourite(kind: PlayerFavouriteKind, virtual_id: u32) -> PlayerFavouriteItemDto {
        PlayerFavouriteItemDto {
            kind,
            virtual_id,
            name: format!("Fav {virtual_id}"),
            logo: format!("https://img.example/fav-{virtual_id}.jpg"),
            group: "News".to_string(),
            added_at: 1,
        }
    }

    fn continue_item(kind: WatchProgressKind, virtual_id: u32) -> ContinueWatchingItemDto {
        ContinueWatchingItemDto {
            kind,
            virtual_id,
            name: format!("Continue {virtual_id}"),
            logo: format!("https://img.example/cont-{virtual_id}.jpg"),
            group: "Drama".to_string(),
            position_secs: 600,
            duration_secs: Some(1200),
            updated_at: 2,
            series_virtual_id: None,
            next: false,
            recording_id: None,
        }
    }

    fn channel(virtual_id: u32) -> SearchChannelDto {
        SearchChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: Some(format!("https://img.example/ch-{virtual_id}.png")),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
        }
    }

    fn state_with(statuses: [RowStatus; 7]) -> HomePageState {
        let mut state = HomePageState::default();
        for (kind, status) in HomeRowKind::ORDER.into_iter().zip(statuses) {
            state.row_mut(kind).status = status;
        }
        state
    }

    #[test]
    fn visible_rows_keep_page_order_and_leave_out_empty_and_hidden() {
        assert_eq!(
            HomeRowKind::ORDER,
            [
                HomeRowKind::ContinueWatching,
                HomeRowKind::Favourites,
                HomeRowKind::OnNow,
                HomeRowKind::LiveSports,
                HomeRowKind::NewestMovies,
                HomeRowKind::NewestSeries,
                HomeRowKind::Recordings,
            ]
        );
        assert_eq!(HomeRowKind::OnNow.title_key(), "LABEL.WEB_PLAYER_HOME_ON_NOW");
        assert_eq!(HomeRowKind::LiveSports.title_key(), "LABEL.WEB_PLAYER_HOME_LIVE_SPORTS");
        assert_eq!(HomeRowKind::LiveSports.index(), 3);
        assert_eq!(HomeRowKind::Recordings.index(), 6);
        assert_eq!(HomeRowKind::Recordings.title_key(), "LABEL.WEB_PLAYER_RECORDINGS");

        let state = state_with([
            RowStatus::Loaded(3),
            RowStatus::Loaded(0),
            RowStatus::Loaded(2),
            RowStatus::Hidden,
            RowStatus::Hidden,
            RowStatus::Loaded(1),
            RowStatus::Hidden,
        ]);
        assert_eq!(
            state.visible_rows(),
            vec![HomeRowKind::ContinueWatching, HomeRowKind::OnNow, HomeRowKind::NewestSeries]
        );

        let state = state_with([
            RowStatus::Loading,
            RowStatus::Failed,
            RowStatus::Loaded(1),
            RowStatus::Loaded(2),
            RowStatus::Hidden,
            RowStatus::Loaded(1),
            RowStatus::Loaded(0),
        ]);
        assert_eq!(
            state.visible_rows(),
            vec![
                HomeRowKind::ContinueWatching,
                HomeRowKind::Favourites,
                HomeRowKind::OnNow,
                HomeRowKind::LiveSports,
                HomeRowKind::NewestSeries,
            ]
        );

        let state = state_with([
            RowStatus::Hidden,
            RowStatus::Loaded(0),
            RowStatus::Loaded(0),
            RowStatus::Hidden,
            RowStatus::Loaded(0),
            RowStatus::Loaded(0),
            RowStatus::Hidden,
        ]);
        assert_eq!(state.visible_rows(), Vec::<HomeRowKind>::new());
        // Without the sports capability the row starts hidden and stays out of the way.
        assert_eq!(HomePageState::default().row(HomeRowKind::LiveSports).status, RowStatus::Hidden);
        assert_eq!(HomePageState::default().row(HomeRowKind::OnNow).status, RowStatus::Loading);
    }

    #[test]
    fn empty_state_needs_every_row_settled_empty_or_hidden() {
        let empty = RowStatus::Loaded(0);
        let hidden = RowStatus::Hidden;
        assert!(state_with([hidden, empty, empty, hidden, empty, empty, empty]).shows_empty_state());
        assert!(state_with([empty, empty, empty, empty, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Loading, empty, empty, empty, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Failed, empty, empty, empty, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Loaded(1), empty, empty, empty, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([empty, empty, empty, RowStatus::Loading, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([empty, empty, empty, empty, empty, empty, RowStatus::Loading]).shows_empty_state());
        assert!(!HomePageState::default().shows_empty_state());
    }

    #[test]
    fn forbidden_error_is_the_only_error_that_hides_a_row() {
        assert!(is_forbidden_error(&Error::Forbidden("feature_disabled".to_string())));
        assert!(!is_forbidden_error(&Error::NotFound));
        assert!(!is_forbidden_error(&Error::RequestError));
    }

    #[test]
    fn active_query_trims_and_needs_two_characters() {
        assert_eq!(active_search_query(""), None);
        assert_eq!(active_search_query("   "), None);
        assert_eq!(active_search_query(" a "), None);
        assert_eq!(active_search_query("ab"), Some("ab".to_string()));
        assert_eq!(active_search_query("  alpha beta "), Some("alpha beta".to_string()));
        assert_eq!(active_search_query("\u{e9}\u{e9}"), Some("\u{e9}\u{e9}".to_string()));
    }

    #[test]
    fn late_search_answer_never_replaces_a_newer_text() {
        let mut search = HomeSearchState::default();
        let first = search.begin("alpha").expect("first text fetches");
        let second = search.begin("beta").expect("second text fetches");
        assert_ne!(first, second);
        assert!(search.loading);
        assert_eq!(search.query.as_deref(), Some("beta"));

        let stale =
            Rc::new(search_result_cards(&MeSearchDto { live: vec![channel(1)], movies: vec![], series: vec![] }));
        assert!(!search.finish(first, Some(stale)));
        assert!(search.result.is_none());
        assert!(search.loading);

        let fresh = Rc::new(search_result_cards(&MeSearchDto { live: vec![], movies: vec![title(7)], series: vec![] }));
        assert!(search.finish(second, Some(fresh)));
        assert!(!search.loading);
        assert!(!search.failed);
        let applied = search.result.expect("fresh answer applied");
        assert_eq!(applied.movies.len(), 1);
        assert_eq!(applied.movies[0].data.title, "Title 7");
    }

    #[test]
    fn clearing_the_search_drops_a_late_answer() {
        let mut search = HomeSearchState::default();
        let generation = search.begin("alpha").expect("text fetches");
        assert_eq!(search.begin("a"), None);
        assert_eq!(search.query, None);
        assert!(!search.loading);

        let late = Rc::new(search_result_cards(&MeSearchDto { live: vec![], movies: vec![title(1)], series: vec![] }));
        assert!(!search.finish(generation, Some(late)));
        assert!(search.result.is_none());
    }

    #[test]
    fn failed_search_answer_is_applied_only_for_the_current_text() {
        let mut search = HomeSearchState::default();
        let first = search.begin("alpha").expect("first text fetches");
        let second = search.begin("beta").expect("second text fetches");
        assert!(!search.finish(first, None));
        assert!(!search.failed);
        assert!(search.finish(second, None));
        assert!(search.failed);
        assert!(!search.loading);
    }

    #[test]
    fn search_sections_list_only_non_empty_kinds_in_order() {
        use super::SearchSectionKind;
        let empty = search_result_cards(&MeSearchDto { live: vec![], movies: vec![], series: vec![] });
        assert_eq!(search_sections(&empty), Vec::<super::SearchSectionKind>::new());
        assert!(!search_has_results(&empty));

        let mixed =
            search_result_cards(&MeSearchDto { live: vec![channel(1)], movies: vec![], series: vec![title(9)] });
        assert_eq!(search_sections(&mixed), vec![SearchSectionKind::Channels, SearchSectionKind::Series]);
        assert!(search_has_results(&mixed));
        assert_eq!(mixed.channels[0].action, action_for_search_channel(&channel(1)));
        assert_eq!(mixed.series[0].action, HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id: 9 });
    }

    #[test]
    fn a_live_sport_card_shows_the_match_and_score_and_plays_its_channel() {
        use crate::app::components::web_player::{LiveSportCard, PlayRequest};
        let card = LiveSportCard {
            title: "Home FC - Away FC".to_string(),
            subtitle: Some("1 - 2".to_string()),
            image_url: Some("https://img.example/home.png".to_string()),
            virtual_id: 42,
            channel_name: "Main TV".to_string(),
            start: 100,
        };
        let entry = super::live_sport_entry(&card);
        assert_eq!(entry.data.title, "Home FC - Away FC");
        assert_eq!(entry.data.subtitle.as_deref(), Some("1 - 2"));
        assert_eq!(entry.data.image_url.as_deref(), Some("https://img.example/home.png"));
        assert!(entry.data.landscape);
        assert!(entry.data.channel);
        assert_eq!(entry.data.progress_percent, None);
        assert_eq!(entry.action, HomeAction::Play(PlayRequest::new(42, "Main TV".to_string(), None)));
    }

    #[test]
    fn favourite_click_plays_live_and_opens_movie_or_series_details() {
        use crate::app::components::web_player::PlayRequest;
        let live = favourite(PlayerFavouriteKind::Live, 11);
        assert_eq!(action_for_favourite(&live), HomeAction::Play(PlayRequest::new(11, "Fav 11".to_string(), None)));
        assert_eq!(
            action_for_favourite(&favourite(PlayerFavouriteKind::Movie, 12)),
            HomeAction::OpenTitle { kind: TitleKind::Movies, virtual_id: 12 }
        );
        assert_eq!(
            action_for_favourite(&favourite(PlayerFavouriteKind::Series, 13)),
            HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id: 13 }
        );
    }

    #[test]
    fn continue_and_catalog_and_search_clicks_follow_their_kind() {
        use crate::app::components::web_player::{PlayProgressTarget, PlayRequest};
        assert_eq!(
            action_for_continue(&continue_item(WatchProgressKind::Movie, 21)),
            HomeAction::Play(PlayRequest::new(
                21,
                "Continue 21".to_string(),
                Some(PlayProgressTarget {
                    kind: WatchProgressKind::Movie,
                    item_id: 21,
                    series_id: None,
                    start_secs: Some(600),
                }),
            ))
        );
        let mut ep = continue_item(WatchProgressKind::Episode, 22);
        ep.series_virtual_id = Some(200);
        assert_eq!(
            action_for_continue(&ep),
            HomeAction::Play(PlayRequest::new(
                22,
                "Continue 22".to_string(),
                Some(PlayProgressTarget {
                    kind: WatchProgressKind::Episode,
                    item_id: 22,
                    series_id: Some(200),
                    start_secs: Some(600),
                }),
            ))
        );
        let mut recording = continue_item(WatchProgressKind::Recording, 24);
        recording.recording_id = Some("rec-24".to_string());
        assert_eq!(
            action_for_continue(&recording),
            HomeAction::Play(PlayRequest::recording(
                "rec-24".to_string(),
                "Continue 24".to_string(),
                Some(PlayProgressTarget {
                    kind: WatchProgressKind::Recording,
                    item_id: 24,
                    series_id: None,
                    start_secs: Some(600),
                }),
            ))
        );
        assert_eq!(
            action_for_catalog(TitleKind::Movies, &title(23)),
            HomeAction::OpenTitle { kind: TitleKind::Movies, virtual_id: 23 }
        );
        assert_eq!(
            action_for_catalog(TitleKind::Series, &title(24)),
            HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id: 24 }
        );
        assert_eq!(
            action_for_search_channel(&channel(25)),
            HomeAction::Play(PlayRequest::new(25, "Channel 25".to_string(), None))
        );
    }

    #[test]
    fn progress_percent_clamps_and_needs_a_duration() {
        assert_eq!(progress_percent(300, None), None);
        assert_eq!(progress_percent(300, Some(0)), None);
        assert_eq!(progress_percent(0, Some(1200)), Some(0));
        assert_eq!(progress_percent(600, Some(1200)), Some(50));
        assert_eq!(progress_percent(1500, Some(1200)), Some(100));
        assert_eq!(progress_percent(1, Some(3)), Some(33));
    }

    #[test]
    fn card_data_picks_shape_image_and_progress_per_source() {
        let live = favourite_entry(&favourite(PlayerFavouriteKind::Live, 31));
        assert!(live.data.landscape);
        assert!(live.data.channel);
        assert_eq!(live.data.image_url.as_deref(), Some("https://img.example/fav-31.jpg"));
        assert_eq!(live.data.progress_percent, None);

        let movie = favourite_entry(&favourite(PlayerFavouriteKind::Movie, 32));
        assert!(!movie.data.landscape);
        assert!(!movie.data.channel);

        let mut blank = favourite(PlayerFavouriteKind::Live, 33);
        blank.logo = "  ".to_string();
        assert_eq!(favourite_entry(&blank).data.image_url, None);

        let resumed = continue_entry(&continue_item(WatchProgressKind::Episode, 34));
        assert!(resumed.data.landscape);
        assert!(!resumed.data.channel);
        assert_eq!(resumed.data.progress_percent, Some(50));

        let mut no_poster = title(35);
        no_poster.poster = Some("   ".to_string());
        let entry = super::catalog_entry(TitleKind::Movies, &no_poster);
        assert_eq!(entry.data.image_url, None);
        assert!(!entry.data.landscape);
    }

    fn programme(title: &str, start_ts: i64, stop_ts: i64) -> UserLiveGuideProgrammeDto {
        UserLiveGuideProgrammeDto {
            start: String::new(),
            start_ts,
            stop: String::new(),
            stop_ts,
            title: title.to_string(),
            description: String::new(),
        }
    }

    fn guide_channel(virtual_id: u32, programmes: Vec<UserLiveGuideProgrammeDto>) -> UserLiveGuideChannelDto {
        UserLiveGuideChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: format!("https://img.example/ch-{virtual_id}.png"),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
            catchup_days: None,
            programmes,
        }
    }

    #[test]
    fn running_programme_covers_start_end_gap_and_empty_guide() {
        let programmes =
            vec![programme("Earlier", 100, 200), programme("Gap show", 300, 400), programme("Later", 500, 600)];
        assert_eq!(running_programme(&programmes, 99).map(|p| p.title.as_str()), None, "before the first");
        assert_eq!(running_programme(&programmes, 100).map(|p| p.title.as_str()), Some("Earlier"), "at the start");
        assert_eq!(running_programme(&programmes, 199).map(|p| p.title.as_str()), Some("Earlier"));
        assert_eq!(running_programme(&programmes, 200).map(|p| p.title.as_str()), None, "at the end it is over");
        assert_eq!(running_programme(&programmes, 250).map(|p| p.title.as_str()), None, "in the gap");
        assert_eq!(running_programme(&programmes, 300).map(|p| p.title.as_str()), Some("Gap show"));
        assert_eq!(running_programme(&programmes, 600).map(|p| p.title.as_str()), None, "after the last");
        assert_eq!(running_programme(&[], 300), None, "no programme at all");
        let backwards = vec![programme("Broken", 400, 100)];
        assert_eq!(running_programme(&backwards, 250), None, "a window that runs backwards never runs");
    }

    #[test]
    fn programme_progress_share_clamps_at_both_borders() {
        assert_eq!(programme_progress_percent(0, 100, 200), Some(0), "before the start");
        assert_eq!(programme_progress_percent(100, 100, 200), Some(0), "at the start");
        assert_eq!(programme_progress_percent(150, 100, 200), Some(50));
        assert_eq!(programme_progress_percent(199, 100, 200), Some(99));
        assert_eq!(programme_progress_percent(200, 100, 200), Some(100), "at the end");
        assert_eq!(programme_progress_percent(300, 100, 200), Some(100), "after the end");
        assert_eq!(programme_progress_percent(150, 100, 100), None, "a window without length");
        assert_eq!(programme_progress_percent(150, 200, 100), None, "a backwards window");
    }

    #[test]
    fn on_now_cards_show_programme_and_channel_and_play_the_channel() {
        use crate::app::components::web_player::PlayRequest;

        let running = guide_channel(41, vec![programme(" News ", 100, 200), programme("Later", 200, 300)]);
        let entry = on_now_entry(&running, 150).expect("a programme runs");
        assert_eq!(entry.data.title, "News");
        assert_eq!(entry.data.subtitle.as_deref(), Some("Channel 41"));
        assert_eq!(entry.data.image_url.as_deref(), Some("https://img.example/ch-41.png"));
        assert!(entry.data.landscape);
        assert!(entry.data.channel);
        assert_eq!(entry.data.progress_percent, Some(50));
        assert_eq!(entry.action, HomeAction::Play(PlayRequest::new(41, "Channel 41".to_string(), None)));

        let idle = guide_channel(42, vec![programme("Later", 500, 600)]);
        assert_eq!(on_now_entry(&idle, 150), None, "no running programme, no card");

        let untitled = guide_channel(43, vec![programme("  ", 100, 200)]);
        assert_eq!(on_now_entry(&untitled, 150), None, "a running programme without a title shows nothing");

        let guide = Rc::new(super::OnNowGuide { channels: vec![running, idle], until: 3600 });
        let shown = |now| {
            let row = ShelfRow::on_now(Rc::clone(&guide), now);
            row.items.iter().map(|entry| (entry.data.title.clone(), entry.data.progress_percent)).collect::<Vec<_>>()
        };
        assert_eq!(shown(50), []);
        assert_eq!(shown(150), [("News".to_string(), Some(50))]);
        assert_eq!(shown(180), [("News".to_string(), Some(80))], "moves on without another read");
        assert_eq!(shown(250), [("Later".to_string(), Some(50))], "the next programme follows");
        assert_eq!(shown(500), [("Later".to_string(), Some(0))], "a channel comes back after a gap");
    }

    #[test]
    fn a_kept_guide_after_a_failed_refresh_shows_every_channel_plainly() {
        use crate::app::components::web_player::PlayRequest;

        let running = guide_channel(41, vec![programme("News", 100, 200)]);
        let idle = guide_channel(42, vec![programme("Later", 500, 600)]);
        let guide = Rc::new(super::OnNowGuide { channels: vec![running, idle], until: 200 });

        let kept = ShelfRow::on_now_kept(Rc::clone(&guide), 250);
        assert_eq!(kept.status, RowStatus::Loaded(2), "the row stays instead of counting zero");
        assert!(kept.guide.is_some(), "the kept guide is read again with the next beat");
        let shown: Vec<_> = kept
            .items
            .iter()
            .map(|entry| (entry.data.title.clone(), entry.data.subtitle.clone(), entry.data.progress_percent))
            .collect();
        assert_eq!(
            shown,
            [("Channel 41".to_string(), None, None), ("Channel 42".to_string(), None, None),],
            "channels without a running programme show no programme line"
        );
        assert_eq!(kept.items[0].action, HomeAction::Play(PlayRequest::new(41, "Channel 41".to_string(), None)));

        let still_running = ShelfRow::on_now_kept(Rc::clone(&guide), 150);
        assert_eq!(still_running.items[0].data.title, "News", "a programme that still runs keeps its line");
        assert_eq!(still_running.items[0].data.subtitle.as_deref(), Some("Channel 41"));
        assert_eq!(still_running.items[1].data.title, "Channel 42");
    }

    #[test]
    fn a_newer_load_only_makes_older_answers_of_its_row_stale() {
        use HomeRowKind::{ContinueWatching, OnNow};

        let mut guards = HomeRowGuards::default();
        let on_now_first = guards.begin(OnNow);
        assert!(guards.is_current(OnNow, on_now_first));
        let continue_gen = guards.begin(ContinueWatching);
        assert!(guards.is_current(OnNow, on_now_first), "a load of another row keeps this answer current");
        assert!(guards.is_current(ContinueWatching, continue_gen));
        let on_now_second = guards.begin(OnNow);
        assert!(!guards.is_current(OnNow, on_now_first), "a slow older answer must not overwrite the newer one");
        assert!(guards.is_current(OnNow, on_now_second));
        assert!(guards.is_current(ContinueWatching, continue_gen));
        assert!(!guards.is_current(OnNow, 0));
        guards.invalidate_all();
        assert!(!guards.is_current(OnNow, on_now_second));
        assert!(!guards.is_current(ContinueWatching, continue_gen));
    }

    fn recording(id: &str, status: TransferStatusDto, completed_at: Option<i64>) -> RecordingTaskDto {
        RecordingTaskDto {
            id: id.to_string(),
            title: format!("Task {id}"),
            kind: RecordingKind::Vod,
            priority: TaskPriorityDto::Normal,
            status,
            retry_attempts: 0,
            transferred_bytes: 10,
            total_bytes: None,
            next_retry_at: None,
            error: None,
            restart_from_beginning_required: false,
            owner_id: None,
            visibility: RecordingVisibility::Private,
            channel_id: None,
            channel_name: Some("HBO".to_string()),
            program_title: Some(format!("Show {id}")),
            program_start: None,
            program_end: None,
            scheduled_start: None,
            scheduled_end: None,
            pre_roll_secs: 0,
            post_roll_secs: 0,
            completed_at,
            filename: None,
            vod_id: Some(7),
            epg: None,
            rule_id: None,
            occurrence_key: None,
            allowed_actions: RecordingAllowedActions::default(),
        }
    }

    fn recording_progress(position_secs: u32) -> WatchProgressDto {
        WatchProgressDto {
            kind: WatchProgressKind::Recording,
            item_id: 7,
            position_secs,
            duration_secs: Some(1200),
            watched: false,
            series_id: None,
            updated_at: 1,
        }
    }

    #[test]
    fn newest_recordings_take_finished_first_and_resume_like_the_recordings_page() {
        use crate::app::components::web_player::{
            recordings::model::RecordingProgressState, PlayProgressTarget, PlayRequest,
        };

        let running = recording("running", TransferStatusDto::Running, Some(9000));
        let failed = recording("failed", TransferStatusDto::Failed, Some(8000));
        let oldest = recording("oldest", TransferStatusDto::Completed, Some(100));
        let newest = recording("newest", TransferStatusDto::Completed, Some(300));
        let middle = recording("middle", TransferStatusDto::Completed, Some(200));
        let tasks: Vec<Rc<RecordingTaskDto>> =
            vec![running, failed, oldest, newest, middle].into_iter().map(Rc::new).collect();

        let mut progress = HashMap::new();
        progress.insert(7, Rc::new(recording_progress(600)));
        let entries = newest_recording_entries(&tasks, &progress, RecordingProgressState::Complete, 2);
        let titles: Vec<&str> = entries.iter().map(|entry| entry.data.title.as_str()).collect();
        assert_eq!(titles, ["Show newest", "Show middle"], "newest finished first, capped at the limit");
        assert_eq!(entries[0].data.subtitle.as_deref(), Some("HBO"));
        assert_eq!(entries[0].data.progress_percent, Some(50));
        assert!(entries[0].data.landscape);
        assert!(!entries[0].data.channel);
        assert_eq!(entries[0].data.image_url, None);
        assert_eq!(
            entries[0].action,
            HomeAction::Play(PlayRequest::recording(
                "newest".to_string(),
                "Show newest".to_string(),
                Some(PlayProgressTarget {
                    kind: WatchProgressKind::Recording,
                    item_id: 7,
                    series_id: None,
                    start_secs: Some(600),
                }),
            ))
        );

        let unloaded = newest_recording_entries(&tasks, &HashMap::new(), RecordingProgressState::Loading, 20);
        assert_eq!(unloaded.len(), 3, "running and failed recordings stay out");
        assert_eq!(unloaded[0].data.progress_percent, None);
        assert_eq!(
            unloaded[0].action,
            HomeAction::Play(PlayRequest::recording(
                "newest".to_string(),
                "Show newest".to_string(),
                Some(PlayProgressTarget {
                    kind: WatchProgressKind::Recording,
                    item_id: 7,
                    series_id: None,
                    start_secs: None,
                }),
            ))
        );
    }

    #[test]
    fn a_return_from_away_refreshes_sports_without_the_watch_gate() {
        assert_eq!(refresh_kinds_after_away(29_999.0, false, true), Vec::<HomeRowKind>::new(), "too short away");
        assert_eq!(
            refresh_kinds_after_away(30_000.0, true, true),
            vec![HomeRowKind::LiveSports],
            "the forbidden watch gate holds back only Continue watching"
        );
        assert_eq!(refresh_kinds_after_away(30_000.0, false, false), vec![HomeRowKind::ContinueWatching]);
        assert_eq!(
            refresh_kinds_after_away(30_000.0, false, true),
            vec![HomeRowKind::ContinueWatching, HomeRowKind::LiveSports]
        );
    }
}
