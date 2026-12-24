use super::super::{
    progress::{progress_percent_clamped, PlayProgressTarget},
    titles::{PlayRequest, RequestGuard},
};
use crate::{error::Error, services::TitleKind};
use shared::model::{
    CatalogTitleDto, ContinueWatchingItemDto, MeSearchDto, PlayerFavouriteItemDto, PlayerFavouriteKind,
    SearchChannelDto, WatchProgressKind,
};
use std::rc::Rc;
use yew::Reducible;

/// Shortest trimmed query the unified search accepts.
pub const SEARCH_MIN_CHARS: usize = 2;

/// One home row, in the order the page shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeRowKind {
    ContinueWatching,
    Favourites,
    NewestMovies,
    NewestSeries,
}

impl HomeRowKind {
    pub const ORDER: [Self; 4] = [Self::ContinueWatching, Self::Favourites, Self::NewestMovies, Self::NewestSeries];

    pub const fn title_key(self) -> &'static str {
        match self {
            Self::ContinueWatching => "LABEL.WEB_PLAYER_HOME_CONTINUE",
            Self::Favourites => "LABEL.WEB_PLAYER_HOME_FAVOURITES",
            Self::NewestMovies => "LABEL.WEB_PLAYER_HOME_NEWEST_MOVIES",
            Self::NewestSeries => "LABEL.WEB_PLAYER_HOME_NEWEST_SERIES",
        }
    }
}

/// Loading state of one row. `Hidden` is only for continue watching without the progress right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Loading,
    Loaded(usize),
    Failed,
    Hidden,
}

/// One shelf: its heading, its status and the cards it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct ShelfRow {
    pub title_key: &'static str,
    pub status: RowStatus,
    pub items: Rc<Vec<Rc<HomeCardEntry>>>,
}

impl ShelfRow {
    pub fn loaded(title_key: &'static str, items: Rc<Vec<Rc<HomeCardEntry>>>) -> Self {
        Self { title_key, status: RowStatus::Loaded(items.len()), items }
    }

    pub fn empty(kind: HomeRowKind, status: RowStatus) -> Self {
        Self { title_key: kind.title_key(), status, items: Rc::default() }
    }
}

/// The four home shelves, each loaded on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct HomePageState {
    pub continue_watching: ShelfRow,
    pub favourites: ShelfRow,
    pub newest_movies: ShelfRow,
    pub newest_series: ShelfRow,
}

impl Default for HomePageState {
    fn default() -> Self {
        let loading = |kind| ShelfRow::empty(kind, RowStatus::Loading);
        Self {
            continue_watching: loading(HomeRowKind::ContinueWatching),
            favourites: loading(HomeRowKind::Favourites),
            newest_movies: loading(HomeRowKind::NewestMovies),
            newest_series: loading(HomeRowKind::NewestSeries),
        }
    }
}

impl HomePageState {
    pub fn row(&self, kind: HomeRowKind) -> &ShelfRow {
        match kind {
            HomeRowKind::ContinueWatching => &self.continue_watching,
            HomeRowKind::Favourites => &self.favourites,
            HomeRowKind::NewestMovies => &self.newest_movies,
            HomeRowKind::NewestSeries => &self.newest_series,
        }
    }

    pub fn row_mut(&mut self, kind: HomeRowKind) -> &mut ShelfRow {
        match kind {
            HomeRowKind::ContinueWatching => &mut self.continue_watching,
            HomeRowKind::Favourites => &mut self.favourites,
            HomeRowKind::NewestMovies => &mut self.newest_movies,
            HomeRowKind::NewestSeries => &mut self.newest_series,
        }
    }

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
pub struct RowUpdate(pub HomeRowKind, pub ShelfRow);

impl Reducible for HomePageState {
    type Action = RowUpdate;

    fn reduce(self: Rc<Self>, RowUpdate(kind, row): RowUpdate) -> Rc<Self> {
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
        PlayerFavouriteKind::Live => {
            HomeAction::Play(PlayRequest { virtual_id: item.virtual_id, title: item.name.clone(), progress: None })
        }
        PlayerFavouriteKind::Movie => HomeAction::OpenTitle { kind: TitleKind::Movies, virtual_id: item.virtual_id },
        PlayerFavouriteKind::Series => HomeAction::OpenTitle { kind: TitleKind::Series, virtual_id: item.virtual_id },
    }
}

/// Movies and episodes from continue watching play at once.
pub fn action_for_continue(item: &ContinueWatchingItemDto) -> HomeAction {
    let progress =
        matches!(item.kind, WatchProgressKind::Movie | WatchProgressKind::Episode).then_some(PlayProgressTarget {
            kind: item.kind,
            item_id: item.virtual_id,
            series_id: (item.kind == WatchProgressKind::Episode).then_some(item.series_virtual_id).flatten(),
            start_secs: Some(item.position_secs),
        });
    HomeAction::Play(PlayRequest { virtual_id: item.virtual_id, title: item.name.clone(), progress })
}

pub fn action_for_catalog(kind: TitleKind, item: &CatalogTitleDto) -> HomeAction {
    HomeAction::OpenTitle { kind, virtual_id: item.virtual_id }
}

pub fn action_for_search_channel(item: &SearchChannelDto) -> HomeAction {
    HomeAction::Play(PlayRequest { virtual_id: item.virtual_id, title: item.name.clone(), progress: None })
}

/// Watched share of a continue watching item in percent, clamped to `100`.
pub fn progress_percent(position_secs: u32, duration_secs: Option<u32>) -> Option<u32> {
    progress_percent_clamped(position_secs, duration_secs)
}

/// What a home card shows. Landscape cards carry a logo or still, portrait cards a poster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeCardData {
    pub title: String,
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
            image_url: image_from_option(item.poster.as_deref()),
            landscape: false,
            channel: false,
            progress_percent: None,
        }
    }

    pub fn from_favourite(item: &PlayerFavouriteItemDto) -> Self {
        Self {
            title: item.name.clone(),
            image_url: image_from(&item.logo),
            landscape: item.kind == PlayerFavouriteKind::Live,
            channel: item.kind == PlayerFavouriteKind::Live,
            progress_percent: None,
        }
    }

    pub fn from_continue(item: &ContinueWatchingItemDto) -> Self {
        Self {
            title: item.name.clone(),
            image_url: image_from(&item.logo),
            landscape: true,
            channel: false,
            progress_percent: progress_percent(item.position_secs, item.duration_secs),
        }
    }

    pub fn from_search_channel(item: &SearchChannelDto) -> Self {
        Self {
            title: item.name.clone(),
            image_url: image_from_option(item.logo.as_deref()),
            landscape: true,
            channel: true,
            progress_percent: None,
        }
    }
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
        continue_entry, favourite_entry, is_forbidden_error, progress_percent, search_has_results, search_result_cards,
        search_sections, HomeAction, HomePageState, HomeRowKind, HomeSearchState, RowStatus, RowUpdate, ShelfRow,
    };
    use crate::{error::Error, services::TitleKind};
    use shared::model::{
        CatalogTitleDto, ContinueWatchingItemDto, MeSearchDto, PlayerFavouriteItemDto, PlayerFavouriteKind,
        SearchChannelDto, WatchProgressKind,
    };
    use std::rc::Rc;
    use yew::Reducible;

    #[test]
    fn rows_that_load_at_the_same_time_keep_each_other() {
        let page = HomeRowKind::ORDER.into_iter().fold(Rc::new(HomePageState::default()), |page, kind| {
            assert!(!page.shows_empty_state());
            page.reduce(RowUpdate(kind, ShelfRow::loaded(kind.title_key(), Rc::default())))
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

    fn state_with(statuses: [RowStatus; 4]) -> HomePageState {
        let mut state = HomePageState::default();
        for (kind, status) in HomeRowKind::ORDER.into_iter().zip(statuses) {
            state.row_mut(kind).status = status;
        }
        state
    }

    #[test]
    fn visible_rows_keep_page_order_and_leave_out_empty_and_hidden() {
        let state = state_with([RowStatus::Loaded(3), RowStatus::Loaded(0), RowStatus::Hidden, RowStatus::Loaded(1)]);
        assert_eq!(state.visible_rows(), vec![HomeRowKind::ContinueWatching, HomeRowKind::NewestSeries]);

        let state = state_with([RowStatus::Loading, RowStatus::Failed, RowStatus::Loaded(2), RowStatus::Hidden]);
        assert_eq!(
            state.visible_rows(),
            vec![HomeRowKind::ContinueWatching, HomeRowKind::Favourites, HomeRowKind::NewestMovies]
        );

        let state = state_with([RowStatus::Hidden, RowStatus::Loaded(0), RowStatus::Loaded(0), RowStatus::Loaded(0)]);
        assert_eq!(state.visible_rows(), Vec::<HomeRowKind>::new());
    }

    #[test]
    fn empty_state_needs_every_row_settled_empty_or_hidden() {
        let empty = RowStatus::Loaded(0);
        assert!(state_with([RowStatus::Hidden, empty, empty, empty]).shows_empty_state());
        assert!(state_with([empty, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Loading, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Failed, empty, empty, empty]).shows_empty_state());
        assert!(!state_with([RowStatus::Loaded(1), empty, empty, empty]).shows_empty_state());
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
    fn favourite_click_plays_live_and_opens_movie_or_series_details() {
        use crate::app::components::web_player::PlayRequest;
        let live = favourite(PlayerFavouriteKind::Live, 11);
        assert_eq!(
            action_for_favourite(&live),
            HomeAction::Play(PlayRequest { virtual_id: 11, title: "Fav 11".to_string(), progress: None })
        );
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
            HomeAction::Play(PlayRequest {
                virtual_id: 21,
                title: "Continue 21".to_string(),
                progress: Some(PlayProgressTarget {
                    kind: WatchProgressKind::Movie,
                    item_id: 21,
                    series_id: None,
                    start_secs: Some(600),
                }),
            })
        );
        let mut ep = continue_item(WatchProgressKind::Episode, 22);
        ep.series_virtual_id = Some(200);
        assert_eq!(
            action_for_continue(&ep),
            HomeAction::Play(PlayRequest {
                virtual_id: 22,
                title: "Continue 22".to_string(),
                progress: Some(PlayProgressTarget {
                    kind: WatchProgressKind::Episode,
                    item_id: 22,
                    series_id: Some(200),
                    start_secs: Some(600),
                }),
            })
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
            HomeAction::Play(PlayRequest { virtual_id: 25, title: "Channel 25".to_string(), progress: None })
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
}
