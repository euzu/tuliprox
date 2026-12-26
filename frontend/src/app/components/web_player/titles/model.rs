use super::super::progress::{resume_position_secs, PlayProgressTarget};
use crate::services::TitleKind;
use shared::model::{
    CatalogDetailsDto, CatalogEpisodeDto, CatalogGroupDto, CatalogSeasonDto, CatalogTitleDto, CatalogTitlePageDto,
    SearchRequest, WatchProgressDto, WatchProgressKind, WebPlayerTitleDto,
};
use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
};

pub const CATALOG_PAGE_LIMIT: usize = 60;
pub const BACKDROP_CACHE_LIMIT: usize = 30;
pub const HOVER_BACKDROP_DELAY_MS: u32 = 250;

/// Payload emitted when the user starts playback from the catalog or details view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayRequest {
    pub item: WebPlayerTitleDto,
    pub title: String,
    pub progress: Option<PlayProgressTarget>,
    /// The episode after this one in the order the details page showed, already built to play.
    pub next_episode: Option<Rc<PlayRequest>>,
}

impl PlayRequest {
    pub fn new(virtual_id: u32, title: String, progress: Option<PlayProgressTarget>) -> Self {
        Self { item: WebPlayerTitleDto::VirtualId(virtual_id), title, progress, next_episode: None }
    }

    pub fn recording(id: String, title: String, progress: Option<PlayProgressTarget>) -> Self {
        Self { item: WebPlayerTitleDto::RecordingId(id), title, progress, next_episode: None }
    }

    /// Id in the playlist, which neither a recording nor a part of an archive has.
    pub fn virtual_id(&self) -> Option<u32> {
        match self.item {
            WebPlayerTitleDto::VirtualId(id) => Some(id),
            WebPlayerTitleDto::RecordingId(_) | WebPlayerTitleDto::Archive(_) => None,
        }
    }

    /// The same request with `next_episode` attached.
    pub fn with_next_episode(mut self, next_episode: Option<Rc<PlayRequest>>) -> Self {
        self.next_episode = next_episode;
        self
    }
}

/// Simple generation counter to ignore stale async responses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestGuard {
    generation: u64,
}

impl RequestGuard {
    pub const fn new() -> Self { Self { generation: 0 } }

    pub fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    pub const fn is_current(&self, generation: u64) -> bool { generation != 0 && generation == self.generation }
}

/// What the search text of the movies and series is compared with, in the order of the menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchField {
    #[default]
    Title,
    RatingGt,
    RatingEq,
    RatingLt,
    YearGt,
    YearEq,
    YearLt,
}

impl SearchField {
    pub const ALL: [Self; 7] =
        [Self::Title, Self::RatingGt, Self::RatingEq, Self::RatingLt, Self::YearGt, Self::YearEq, Self::YearLt];

    /// Name in the request and in the menu.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::RatingGt => "rating_gt",
            Self::RatingEq => "rating_eq",
            Self::RatingLt => "rating_lt",
            Self::YearGt => "year_gt",
            Self::YearEq => "year_eq",
            Self::YearLt => "year_lt",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> { Self::ALL.into_iter().find(|field| field.id() == id) }

    /// The label key of the value and the sign of the comparison.
    pub const fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Title => ("LABEL.TITLE", ""),
            Self::RatingGt => ("LABEL.RATING", ">"),
            Self::RatingEq => ("LABEL.RATING", "="),
            Self::RatingLt => ("LABEL.RATING", "<"),
            Self::YearGt => ("LABEL.WEB_PLAYER_YEAR", ">"),
            Self::YearEq => ("LABEL.WEB_PLAYER_YEAR", "="),
            Self::YearLt => ("LABEL.WEB_PLAYER_YEAR", "<"),
        }
    }
}

/// Search text with the field it belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleSearch {
    pub text: String,
    pub field: SearchField,
    pub regex: bool,
}

impl TitleSearch {
    /// The search the field asks for; `None` for no text, `Err` when a number is wanted but not written yet.
    pub fn from_request(request: &SearchRequest) -> Result<Option<Self>, ()> {
        let (text, fields, regex) = match request {
            SearchRequest::Clear => return Ok(None),
            SearchRequest::Text(text, fields) => (text.trim(), fields, false),
            SearchRequest::Regexp(text, fields) => (text.trim(), fields, true),
        };
        if text.is_empty() {
            return Ok(None);
        }
        let field = fields
            .as_ref()
            .and_then(|fields| fields.first())
            .and_then(|field| SearchField::from_id(field))
            .unwrap_or_default();
        if field == SearchField::Title {
            return Ok(Some(Self { text: text.to_string(), field, regex }));
        }
        let text = text.replace(',', ".");
        if text.parse::<f64>().is_ok_and(f64::is_finite) {
            Ok(Some(Self { text, field, regex: false }))
        } else {
            Err(())
        }
    }
}

/// Order of the movies and series, in the order of the menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TitleSort {
    #[default]
    Playlist,
    TitleAsc,
    TitleDesc,
    RatingDesc,
    RatingAsc,
    YearDesc,
    YearAsc,
    AddedDesc,
}

impl TitleSort {
    pub const ALL: [Self; 8] = [
        Self::Playlist,
        Self::TitleAsc,
        Self::TitleDesc,
        Self::RatingDesc,
        Self::RatingAsc,
        Self::YearDesc,
        Self::YearAsc,
        Self::AddedDesc,
    ];

    /// The `sort` and `order` of the request; `None` for the order of the playlist.
    pub const fn request(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Playlist => None,
            Self::TitleAsc => Some(("title", "asc")),
            Self::TitleDesc => Some(("title", "desc")),
            Self::RatingDesc => Some(("rating", "desc")),
            Self::RatingAsc => Some(("rating", "asc")),
            Self::YearDesc => Some(("year", "desc")),
            Self::YearAsc => Some(("year", "asc")),
            Self::AddedDesc => Some(("added", "desc")),
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Playlist => "LABEL.WEB_PLAYER_SORT_PLAYLIST",
            Self::TitleAsc => "LABEL.WEB_PLAYER_SORT_TITLE_ASC",
            Self::TitleDesc => "LABEL.WEB_PLAYER_SORT_TITLE_DESC",
            Self::RatingDesc => "LABEL.WEB_PLAYER_SORT_RATING_DESC",
            Self::RatingAsc => "LABEL.WEB_PLAYER_SORT_RATING_ASC",
            Self::YearDesc => "LABEL.WEB_PLAYER_SORT_YEAR_DESC",
            Self::YearAsc => "LABEL.WEB_PLAYER_SORT_YEAR_ASC",
            Self::AddedDesc => "LABEL.WEB_PLAYER_SORT_ADDED_DESC",
        }
    }

    /// Name in the menu and in the browser storage.
    pub fn id(self) -> String { self.request().map_or_else(String::new, |(sort, order)| format!("{sort}_{order}")) }

    pub fn from_id(id: &str) -> Option<Self> { Self::ALL.into_iter().find(|sort| sort.id() == id) }
}

/// Filter and order identifying one paged catalog query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogQueryKey {
    pub kind: TitleKind,
    pub group: Option<String>,
    pub search: Option<TitleSearch>,
    pub sort: TitleSort,
}

impl CatalogQueryKey {
    pub fn new(kind: TitleKind, group: Option<String>, search: Option<TitleSearch>, sort: TitleSort) -> Self {
        // The server compares the name as it stands.
        let group = group.filter(|value| !value.trim().is_empty());
        Self { kind, group, search, sort }
    }
}

/// Result of applying a completed page response to `CatalogPagingState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFinishOutcome {
    Applied,
    Failed,
    Dropped,
    DroppedStartPending,
}

/// Paging state keeping only loaded pages for the active group and search filter.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogPagingState {
    pub active_query: CatalogQueryKey,
    generation: u64,
    in_flight: Option<u64>,
    pending_reload: bool,
    pub items: Rc<Vec<Rc<CatalogTitleDto>>>,
    pub next_offset: Option<usize>,
    pub error: bool,
}

impl CatalogPagingState {
    pub fn new(kind: TitleKind) -> Self {
        Self {
            active_query: CatalogQueryKey::new(kind, None, None, TitleSort::Playlist),
            generation: 1,
            in_flight: None,
            pending_reload: false,
            items: Rc::new(Vec::new()),
            next_offset: Some(0),
            error: false,
        }
    }

    pub fn is_loading_initial(&self) -> bool {
        self.items.is_empty() && (self.in_flight.is_some() || self.pending_reload)
    }

    pub fn is_loading_more(&self) -> bool { !self.items.is_empty() && self.in_flight.is_some() }

    pub fn can_load_more(&self) -> bool {
        self.next_offset.is_some() && self.in_flight.is_none() && !self.pending_reload && !self.error
    }

    /// Resets paging for a new group, search, or kind. Returns `true` when the query changed.
    pub fn reset_query(&mut self, query: CatalogQueryKey) -> bool {
        if self.active_query == query {
            return false;
        }
        self.active_query = query;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.items = Rc::new(Vec::new());
        self.next_offset = Some(0);
        self.error = false;
        self.pending_reload = self.in_flight.is_some();
        true
    }

    /// Clears the failed state so the caller can attempt the next page again.
    pub fn retry(&mut self) -> bool {
        if self.in_flight.is_some() {
            return false;
        }
        self.error = false;
        self.next_offset.is_some()
    }

    /// Starts at most one page request at a time for the active query.
    pub fn begin_next_page(&mut self) -> Option<(u64, CatalogQueryKey, usize)> {
        if self.in_flight.is_some() || self.error {
            return None;
        }
        let offset = self.next_offset?;
        self.pending_reload = false;
        self.in_flight = Some(self.generation);
        Some((self.generation, self.active_query.clone(), offset))
    }

    /// Applies one finished page request or drops it if it belongs to an older query.
    pub fn finish_page(
        &mut self,
        req_gen: u64,
        req_query: &CatalogQueryKey,
        req_offset: usize,
        result: Option<CatalogTitlePageDto>,
    ) -> PageFinishOutcome {
        self.in_flight = None;
        if req_gen != self.generation || req_query != &self.active_query {
            if self.pending_reload {
                self.pending_reload = false;
                return PageFinishOutcome::DroppedStartPending;
            }
            return PageFinishOutcome::Dropped;
        }
        self.pending_reload = false;
        if let Some(page) = result {
            let empty_page = page.items.is_empty();
            if req_offset == 0 {
                self.items = Rc::new(page.items.into_iter().map(Rc::new).collect());
            } else if !empty_page {
                Rc::make_mut(&mut self.items).extend(page.items.into_iter().map(Rc::new));
            }
            self.next_offset = if empty_page && req_offset > 0 { None } else { page.next_offset };
            self.error = false;
            PageFinishOutcome::Applied
        } else {
            self.error = true;
            PageFinishOutcome::Failed
        }
    }
}

/// Whether the backdrop image is a landscape backdrop or a blurred poster fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropKind {
    Backdrop,
    BlurredPoster,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackdropImage {
    pub url: String,
    pub kind: BackdropKind,
}

/// Stored metadata cached from the non-loading details route for grid hover/focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedTitleDetails {
    pub backdrop: Option<BackdropImage>,
    pub genre: Option<String>,
}

impl CachedTitleDetails {
    pub fn from_dto(dto: &CatalogDetailsDto, fallback_poster: Option<&str>) -> Self {
        let poster = dto.poster.as_deref().or(fallback_poster);
        let backdrop = choose_backdrop(&dto.backdrops, poster);
        let genre = dto.genre.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        Self { backdrop, genre }
    }
}

/// Picks the first non-empty backdrop URL or falls back to a blurred poster.
pub fn choose_backdrop(backdrops: &[String], poster: Option<&str>) -> Option<BackdropImage> {
    if let Some(url) = backdrops.iter().map(|entry| entry.trim()).find(|entry| !entry.is_empty()) {
        return Some(BackdropImage { url: url.to_string(), kind: BackdropKind::Backdrop });
    }
    poster
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|url| BackdropImage { url: url.to_string(), kind: BackdropKind::BlurredPoster })
}

/// Bounded cache keeping at most `BACKDROP_CACHE_LIMIT` (30) resolved detail entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackdropCache {
    entries: VecDeque<((TitleKind, u32), CachedTitleDetails)>,
}

impl BackdropCache {
    #[cfg(test)]
    pub fn len(&self) -> usize { self.entries.len() }

    pub fn get(&mut self, kind: TitleKind, virtual_id: u32) -> Option<CachedTitleDetails> {
        let idx = self.entries.iter().position(|(key, _)| *key == (kind, virtual_id))?;
        let (key, value) = self.entries.remove(idx)?;
        self.entries.push_back((key, value.clone()));
        Some(value)
    }

    pub fn insert(&mut self, kind: TitleKind, virtual_id: u32, details: CachedTitleDetails) {
        if let Some(idx) = self.entries.iter().position(|(key, _)| *key == (kind, virtual_id)) {
            self.entries.remove(idx);
        } else if self.entries.len() >= BACKDROP_CACHE_LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back(((kind, virtual_id), details));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackdropSelectOutcome {
    Cached(CachedTitleDetails),
    Fetch { seq: u64, kind: TitleKind, virtual_id: u32 },
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackdropFinishOutcome {
    Applied(CachedTitleDetails),
    Dropped,
    DroppedStartNext { seq: u64, kind: TitleKind, virtual_id: u32 },
}

/// Serializes stored-detail backdrop lookups to one request at a time and drops stale answers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackdropRequestState {
    wanted: Option<(TitleKind, u32, Option<String>)>,
    in_flight: Option<(u64, TitleKind, u32)>,
    next_seq: u64,
    cache: BackdropCache,
}

impl BackdropRequestState {
    pub fn clear_wanted(&mut self) { self.wanted = None; }

    pub fn cache_details(&mut self, kind: TitleKind, virtual_id: u32, details: CachedTitleDetails) {
        self.cache.insert(kind, virtual_id, details);
    }

    pub fn peek_genre(&mut self, kind: TitleKind, virtual_id: u32) -> Option<String> {
        self.cache.get(kind, virtual_id).and_then(|entry| entry.genre)
    }

    pub fn select(&mut self, kind: TitleKind, virtual_id: u32, poster: Option<String>) -> BackdropSelectOutcome {
        self.wanted = Some((kind, virtual_id, poster));
        if let Some(cached) = self.cache.get(kind, virtual_id) {
            return BackdropSelectOutcome::Cached(cached);
        }
        if self.in_flight.is_some() {
            return BackdropSelectOutcome::Queued;
        }
        let seq = self.take_seq();
        self.in_flight = Some((seq, kind, virtual_id));
        BackdropSelectOutcome::Fetch { seq, kind, virtual_id }
    }

    pub fn finish(
        &mut self,
        seq: u64,
        kind: TitleKind,
        virtual_id: u32,
        result: Option<CachedTitleDetails>,
    ) -> BackdropFinishOutcome {
        if self.in_flight.is_some_and(|(active_seq, _, _)| active_seq == seq) {
            self.in_flight = None;
        }
        let Some((wanted_kind, wanted_id, wanted_poster)) = self.wanted.clone() else {
            return BackdropFinishOutcome::Dropped;
        };
        if wanted_kind != kind || wanted_id != virtual_id {
            if let Some(cached) = self.cache.get(wanted_kind, wanted_id) {
                return BackdropFinishOutcome::Applied(cached);
            }
            if self.in_flight.is_none() {
                let next_seq = self.take_seq();
                self.in_flight = Some((next_seq, wanted_kind, wanted_id));
                return BackdropFinishOutcome::DroppedStartNext {
                    seq: next_seq,
                    kind: wanted_kind,
                    virtual_id: wanted_id,
                };
            }
            return BackdropFinishOutcome::Dropped;
        }
        let resolved = match result {
            Some(details) => {
                self.cache.insert(kind, virtual_id, details.clone());
                details
            }
            None => CachedTitleDetails { backdrop: choose_backdrop(&[], wanted_poster.as_deref()), genre: None },
        };
        BackdropFinishOutcome::Applied(resolved)
    }

    fn take_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.next_seq
    }
}

/// Grid navigation keys handled on poster cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridNavKey {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

impl GridNavKey {
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "ArrowLeft" => Some(Self::Left),
            "ArrowRight" => Some(Self::Right),
            "ArrowUp" => Some(Self::Up),
            "ArrowDown" => Some(Self::Down),
            "Home" => Some(Self::Home),
            "End" => Some(Self::End),
            _ => None,
        }
    }
}

/// Computes the next focused card index in a `cols`-column grid, respecting RTL horizontal movement.
pub fn grid_move_index(current: usize, count: usize, cols: usize, key: GridNavKey, is_rtl: bool) -> Option<usize> {
    if count == 0 || current >= count {
        return None;
    }
    let cols = cols.max(1);
    let forward = |idx: usize| (idx + 1 < count).then_some(idx + 1);
    let backward = |idx: usize| idx.checked_sub(1);
    match key {
        GridNavKey::Left => {
            if is_rtl {
                forward(current)
            } else {
                backward(current)
            }
        }
        GridNavKey::Right => {
            if is_rtl {
                backward(current)
            } else {
                forward(current)
            }
        }
        GridNavKey::Up => current.checked_sub(cols),
        GridNavKey::Down => {
            let current_row = current / cols;
            let last_row = (count - 1) / cols;
            if current_row < last_row {
                Some((current + cols).min(count - 1))
            } else {
                None
            }
        }
        GridNavKey::Home => (current != 0).then_some(0),
        GridNavKey::End => (current + 1 < count).then_some(count - 1),
    }
}

/// Computes the next focused card index inside one sideways row, respecting RTL horizontal movement.
pub fn row_move_index(current: usize, count: usize, key: GridNavKey, is_rtl: bool) -> Option<usize> {
    if count == 0 || current >= count {
        return None;
    }
    let forward = |idx: usize| (idx + 1 < count).then_some(idx + 1);
    let backward = |idx: usize| idx.checked_sub(1);
    match key {
        GridNavKey::Left => {
            if is_rtl {
                forward(current)
            } else {
                backward(current)
            }
        }
        GridNavKey::Right => {
            if is_rtl {
                backward(current)
            } else {
                forward(current)
            }
        }
        GridNavKey::Up | GridNavKey::Down => None,
        GridNavKey::Home => (current != 0).then_some(0),
        GridNavKey::End => (current + 1 < count).then_some(count - 1),
    }
}

pub fn search_query_from_request(request: &SearchRequest) -> Option<String> {
    match request {
        SearchRequest::Clear => None,
        SearchRequest::Text(text, _) | SearchRequest::Regexp(text, _) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }
}

pub fn format_rating(rating: Option<f64>) -> Option<String> {
    rating.filter(|value| value.is_finite() && *value > 0.0).map(|value| format!("{value:.1}"))
}

pub fn total_group_count(groups: &[CatalogGroupDto]) -> usize {
    groups.iter().fold(0usize, |acc, entry| acc.saturating_add(entry.count))
}

/// The name of an episode without the `S01E02` and the series name many sources put before it.
pub fn episode_name(episode: &CatalogEpisodeDto) -> &str {
    let title = episode.title.trim();
    let code = format!("s{:02}e{:02}", episode.season, episode.episode);
    // Only ASCII letters change, so the position fits the original too.
    title.to_ascii_lowercase().find(&code).map_or(title, |at| {
        title[at + code.len()..].trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | ':' | '.' | '|'))
    })
}

pub fn episode_play_title(series_title: &str, episode: &CatalogEpisodeDto) -> String {
    let series_trimmed = series_title.trim();
    let code = format!("S{:02}E{:02}", episode.season, episode.episode);
    let ep_trimmed = episode_name(episode);
    if series_trimmed.is_empty() {
        if ep_trimmed.is_empty() {
            code
        } else {
            format!("{code} - {ep_trimmed}")
        }
    } else if ep_trimmed.is_empty() {
        format!("{series_trimmed} {code}")
    } else {
        format!("{series_trimmed} - {code} {ep_trimmed}")
    }
}

pub fn first_playable_episode(seasons: &[CatalogSeasonDto], active_season: Option<u32>) -> Option<&CatalogEpisodeDto> {
    if let Some(season_num) = active_season {
        if let Some(ep) = seasons.iter().find(|s| s.season == season_num).and_then(|s| s.episodes.first()) {
            return Some(ep);
        }
    }
    seasons.iter().find_map(|season| season.episodes.first())
}

/// Start position of one episode under the rules of the details page.
pub fn episode_start_secs(
    progress_by_episode: &HashMap<u32, WatchProgressDto>,
    progress_loaded: bool,
    episode: &CatalogEpisodeDto,
) -> Option<u32> {
    progress_by_episode.get(&episode.virtual_id).map_or_else(
        || progress_loaded.then_some(0),
        |dto| Some(resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched)),
    )
}

/// Play requests of all episodes in listed order, each linked to its successor. A linked
/// successor starts with an unknown position: it may have been watched since the listing.
pub fn episode_play_requests(
    series_title: &str,
    series_id: u32,
    seasons: &[CatalogSeasonDto],
    progress_by_episode: &HashMap<u32, WatchProgressDto>,
    progress_loaded: bool,
) -> Vec<Rc<PlayRequest>> {
    // Built back to front so each request already holds its successor, then turned around.
    let mut requests: Vec<Rc<PlayRequest>> = Vec::new();
    let mut next: Option<Rc<PlayRequest>> = None;
    for season in seasons.iter().rev() {
        for episode in season.episodes.iter().rev() {
            let request = |start_secs| {
                PlayRequest::new(
                    episode.virtual_id,
                    episode_play_title(series_title, episode),
                    Some(PlayProgressTarget {
                        kind: WatchProgressKind::Episode,
                        item_id: episode.virtual_id,
                        series_id: Some(series_id),
                        start_secs,
                    }),
                )
                .with_next_episode(next.clone())
            };
            requests.push(Rc::new(request(episode_start_secs(progress_by_episode, progress_loaded, episode))));
            // It may have been watched by the time the episode before ends, so the player asks for its position then.
            next = Some(Rc::new(request(None)));
        }
    }
    requests.reverse();
    requests
}

/// Picks the hero episode and its resumable position (or `0` when none can resume).
pub fn series_hero_episode<'a>(
    seasons: &'a [CatalogSeasonDto],
    active_season: Option<u32>,
    progress_by_episode: &HashMap<u32, WatchProgressDto>,
) -> Option<(&'a CatalogEpisodeDto, u32)> {
    let best = seasons
        .iter()
        .filter(|season| active_season.is_none_or(|selected| season.season == selected))
        .flat_map(|season| season.episodes.iter())
        .filter_map(|episode| {
            let dto = progress_by_episode.get(&episode.virtual_id)?;
            let pos = resume_position_secs(dto.position_secs, dto.duration_secs, dto.watched);
            (pos > 0).then_some((dto.updated_at, episode, pos))
        })
        .max_by_key(|(updated_at, _, _)| *updated_at)
        .map(|(_, episode, pos)| (episode, pos));
    best.or_else(|| first_playable_episode(seasons, active_season).map(|ep| (ep, 0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_title(virtual_id: u32) -> CatalogTitleDto {
        CatalogTitleDto {
            virtual_id,
            title: format!("Title {virtual_id}"),
            group: "Drama".to_string(),
            poster: Some(format!("https://img.example/{virtual_id}.jpg")),
            rating: Some(8.2),
            year: Some(2025),
            added: None,
        }
    }

    #[test]
    fn paging_state_loads_sequentially_and_drops_late_answers_from_older_query() {
        let mut paging = CatalogPagingState::new(TitleKind::Movies);
        let (gen1, q1, off1) = paging.begin_next_page().expect("initial page starts");
        assert_eq!(off1, 0);
        // Never more than one page request at a time.
        assert!(paging.begin_next_page().is_none());

        // Switching group while page 1 is in flight invalidates gen1 and schedules reload.
        assert!(paging.reset_query(CatalogQueryKey::new(
            TitleKind::Movies,
            Some("Comedy".to_string()),
            None,
            TitleSort::Playlist
        )));
        assert!(paging.is_loading_initial());
        assert!(paging.begin_next_page().is_none());

        let stale_page = CatalogTitlePageDto { items: vec![sample_title(1)], next_offset: Some(60) };
        assert_eq!(paging.finish_page(gen1, &q1, off1, Some(stale_page)), PageFinishOutcome::DroppedStartPending);
        assert!(paging.items.is_empty());

        let (gen2, q2, off2) = paging.begin_next_page().expect("pending reload starts now");
        assert_eq!(off2, 0);
        assert_eq!(q2.group.as_deref(), Some("Comedy"));

        let page1 = CatalogTitlePageDto { items: vec![sample_title(10)], next_offset: Some(60) };
        assert_eq!(paging.finish_page(gen2, &q2, off2, Some(page1)), PageFinishOutcome::Applied);
        assert_eq!(paging.items.len(), 1);
        assert_eq!(paging.next_offset, Some(60));

        let (gen3, q3, off3) = paging.begin_next_page().expect("next page starts");
        assert_eq!(off3, 60);
        let page2 = CatalogTitlePageDto { items: vec![sample_title(11)], next_offset: None };
        assert_eq!(paging.finish_page(gen3, &q3, off3, Some(page2)), PageFinishOutcome::Applied);
        assert_eq!(paging.items.len(), 2);
        assert_eq!(paging.next_offset, None);
        assert!(!paging.can_load_more());
    }

    #[test]
    fn search_reads_the_field_and_waits_for_a_number() {
        let request =
            |text: &str, field: &str| SearchRequest::Text(text.to_string(), Some(Rc::new(vec![field.to_string()])));
        let search = |text: &str, field, regex| Ok(Some(TitleSearch { text: text.to_string(), field, regex }));
        assert_eq!(TitleSearch::from_request(&request(" space ", "title")), search("space", SearchField::Title, false));
        assert_eq!(
            TitleSearch::from_request(&request("7,5", "rating_gt")),
            search("7.5", SearchField::RatingGt, false)
        );
        assert_eq!(TitleSearch::from_request(&request("new", "year_eq")), Err(()));
        assert_eq!(TitleSearch::from_request(&request("  ", "year_eq")), Ok(None));
        assert_eq!(TitleSearch::from_request(&SearchRequest::Clear), Ok(None));
        let pattern = SearchRequest::Regexp("^a".to_string(), None);
        assert_eq!(TitleSearch::from_request(&pattern), search("^a", SearchField::Title, true));
    }

    #[test]
    fn fields_and_orders_are_found_by_their_id() {
        for field in SearchField::ALL {
            assert_eq!(SearchField::from_id(field.id()), Some(field));
        }
        for sort in TitleSort::ALL {
            assert_eq!(TitleSort::from_id(&sort.id()), Some(sort));
        }
    }

    #[test]
    fn paging_state_search_resets_paging_and_handles_retry() {
        let mut paging = CatalogPagingState::new(TitleKind::Series);
        let (gen1, q1, off1) = paging.begin_next_page().expect("first request");
        assert_eq!(paging.finish_page(gen1, &q1, off1, None), PageFinishOutcome::Failed);
        assert!(paging.error);
        assert!(!paging.can_load_more());
        assert!(paging.retry());

        let (gen2, q2, off2) = paging.begin_next_page().expect("retry request");
        let page = CatalogTitlePageDto { items: vec![sample_title(20)], next_offset: Some(60) };
        assert_eq!(paging.finish_page(gen2, &q2, off2, Some(page)), PageFinishOutcome::Applied);

        let search = Some(TitleSearch { text: "bridge".to_string(), ..TitleSearch::default() });
        let query = |sort| CatalogQueryKey::new(TitleKind::Series, None, search.clone(), sort);
        assert!(paging.reset_query(query(TitleSort::Playlist)));
        assert!(!paging.reset_query(query(TitleSort::Playlist)));
        assert!(paging.reset_query(query(TitleSort::YearDesc)), "another order starts from the first page");
        assert!(paging.items.is_empty());
        assert_eq!(paging.next_offset, Some(0));
    }

    #[test]
    fn paging_state_keeps_item_rc_pointers_across_appended_pages() {
        let mut paging = CatalogPagingState::new(TitleKind::Movies);
        let (gen1, q1, off1) = paging.begin_next_page().expect("page 1 starts");
        let page1 = CatalogTitlePageDto { items: vec![sample_title(1), sample_title(2)], next_offset: Some(2) };
        assert_eq!(paging.finish_page(gen1, &q1, off1, Some(page1)), PageFinishOutcome::Applied);

        let first_snapshot = Rc::clone(&paging.items);
        let first_item_ptr = Rc::clone(&first_snapshot[0]);
        let second_item_ptr = Rc::clone(&first_snapshot[1]);

        let (gen2, q2, off2) = paging.begin_next_page().expect("page 2 starts");
        let page2 = CatalogTitlePageDto { items: vec![sample_title(3)], next_offset: None };
        assert_eq!(paging.finish_page(gen2, &q2, off2, Some(page2)), PageFinishOutcome::Applied);

        assert!(!Rc::ptr_eq(&first_snapshot, &paging.items));
        assert_eq!(first_snapshot.len(), 2);
        assert_eq!(paging.items.len(), 3);
        assert!(Rc::ptr_eq(&first_item_ptr, &paging.items[0]));
        assert!(Rc::ptr_eq(&second_item_ptr, &paging.items[1]));
        assert_eq!(paging.items[2].virtual_id, 3);
    }

    #[test]
    fn choose_backdrop_prefers_first_non_empty_backdrop_then_blurred_poster() {
        assert_eq!(
            choose_backdrop(&["  ".to_string(), "https://img/bg.jpg".to_string()], Some("https://img/p.jpg")),
            Some(BackdropImage { url: "https://img/bg.jpg".to_string(), kind: BackdropKind::Backdrop })
        );
        assert_eq!(
            choose_backdrop(&[String::new()], Some(" https://img/p.jpg ")),
            Some(BackdropImage { url: "https://img/p.jpg".to_string(), kind: BackdropKind::BlurredPoster })
        );
        assert_eq!(choose_backdrop(&[], Some("  ")), None);
    }

    #[test]
    fn backdrop_cache_caps_at_thirty_and_request_state_serializes_and_drops_late() {
        let mut cache = BackdropCache::default();
        for id in 1..=35u32 {
            cache.insert(
                TitleKind::Movies,
                id,
                CachedTitleDetails { backdrop: None, genre: Some(format!("Genre {id}")) },
            );
        }
        assert_eq!(cache.len(), BACKDROP_CACHE_LIMIT);
        assert!(cache.get(TitleKind::Movies, 1).is_none());
        assert!(cache.get(TitleKind::Movies, 35).is_some());

        let mut state = BackdropRequestState::default();
        let first = state.select(TitleKind::Movies, 100, Some("https://p/100.jpg".to_string()));
        let seq1 = match first {
            BackdropSelectOutcome::Fetch { seq, .. } => seq,
            other => panic!("expected fetch, got {other:?}"),
        };

        // Moving to 101 and then 102 while 100 is in flight queues without launching concurrent requests.
        assert_eq!(
            state.select(TitleKind::Movies, 101, Some("https://p/101.jpg".to_string())),
            BackdropSelectOutcome::Queued
        );
        assert_eq!(
            state.select(TitleKind::Movies, 102, Some("https://p/102.jpg".to_string())),
            BackdropSelectOutcome::Queued
        );

        // Late answer for 100 is dropped and triggers fetch for 102 (skipping intermediate 101).
        let finish1 = state.finish(
            seq1,
            TitleKind::Movies,
            100,
            Some(CachedTitleDetails {
                backdrop: Some(BackdropImage { url: "https://bg/100.jpg".to_string(), kind: BackdropKind::Backdrop }),
                genre: Some("Drama".to_string()),
            }),
        );
        let seq2 = match finish1 {
            BackdropFinishOutcome::DroppedStartNext { seq, virtual_id, .. } => {
                assert_eq!(virtual_id, 102);
                seq
            }
            other => panic!("expected DroppedStartNext, got {other:?}"),
        };

        let expected = CachedTitleDetails {
            backdrop: Some(BackdropImage { url: "https://bg/102.jpg".to_string(), kind: BackdropKind::Backdrop }),
            genre: Some("Thriller".to_string()),
        };
        assert_eq!(
            state.finish(seq2, TitleKind::Movies, 102, Some(expected.clone())),
            BackdropFinishOutcome::Applied(expected.clone())
        );

        // Selecting 102 again hits the cache immediately without fetching.
        assert_eq!(
            state.select(TitleKind::Movies, 102, Some("https://p/102.jpg".to_string())),
            BackdropSelectOutcome::Cached(expected)
        );
    }

    #[test]
    fn grid_move_index_handles_ltr_rtl_and_partial_last_row() {
        // 8 items in a 3-column grid:
        // [0, 1, 2]
        // [3, 4, 5]
        // [6, 7]
        assert_eq!(grid_move_index(0, 8, 3, GridNavKey::Left, false), None);
        assert_eq!(grid_move_index(0, 8, 3, GridNavKey::Right, false), Some(1));
        assert_eq!(grid_move_index(0, 8, 3, GridNavKey::Down, false), Some(3));
        assert_eq!(grid_move_index(5, 8, 3, GridNavKey::Down, false), Some(7));
        assert_eq!(grid_move_index(6, 8, 3, GridNavKey::Down, false), None);
        assert_eq!(grid_move_index(7, 8, 3, GridNavKey::Up, false), Some(4));
        assert_eq!(grid_move_index(4, 8, 3, GridNavKey::Home, false), Some(0));
        assert_eq!(grid_move_index(4, 8, 3, GridNavKey::End, false), Some(7));

        // RTL flips Left/Right horizontally.
        assert_eq!(grid_move_index(0, 8, 3, GridNavKey::Left, true), Some(1));
        assert_eq!(grid_move_index(1, 8, 3, GridNavKey::Right, true), Some(0));
        assert_eq!(grid_move_index(0, 8, 3, GridNavKey::Right, true), None);
    }

    #[test]
    fn row_move_index_moves_sideways_only_and_mirrors_rtl() {
        assert_eq!(row_move_index(0, 5, GridNavKey::Left, false), None);
        assert_eq!(row_move_index(0, 5, GridNavKey::Right, false), Some(1));
        assert_eq!(row_move_index(4, 5, GridNavKey::Right, false), None);
        assert_eq!(row_move_index(4, 5, GridNavKey::Left, false), Some(3));
        assert_eq!(row_move_index(2, 5, GridNavKey::Up, false), None);
        assert_eq!(row_move_index(2, 5, GridNavKey::Down, false), None);
        assert_eq!(row_move_index(2, 5, GridNavKey::Home, false), Some(0));
        assert_eq!(row_move_index(0, 5, GridNavKey::Home, false), None);
        assert_eq!(row_move_index(2, 5, GridNavKey::End, false), Some(4));
        assert_eq!(row_move_index(4, 5, GridNavKey::End, false), None);
        assert_eq!(row_move_index(0, 0, GridNavKey::Right, false), None);
        assert_eq!(row_move_index(5, 5, GridNavKey::Right, false), None);

        // RTL flips Left/Right horizontally.
        assert_eq!(row_move_index(0, 5, GridNavKey::Left, true), Some(1));
        assert_eq!(row_move_index(1, 5, GridNavKey::Right, true), Some(0));
        assert_eq!(row_move_index(0, 5, GridNavKey::Right, true), None);
    }

    #[test]
    fn series_hero_episode_prefers_newest_resumable_in_scope_and_falls_back_to_first() {
        use shared::model::WatchProgressKind;
        let ep = |virtual_id, season, episode| CatalogEpisodeDto {
            virtual_id,
            season,
            episode,
            title: format!("Ep {virtual_id}"),
            plot: None,
            duration: None,
            still: None,
            container_extension: None,
        };
        let seasons = vec![
            CatalogSeasonDto { season: 1, episodes: vec![ep(101, 1, 1), ep(102, 1, 2)] },
            CatalogSeasonDto { season: 2, episodes: vec![ep(201, 2, 1)] },
        ];
        let mut map = HashMap::new();
        assert_eq!(series_hero_episode(&seasons, None, &map).map(|(e, p)| (e.virtual_id, p)), Some((101, 0)));

        map.insert(
            102,
            WatchProgressDto {
                kind: WatchProgressKind::Episode,
                item_id: 102,
                position_secs: 180,
                duration_secs: Some(1200),
                watched: false,
                series_id: Some(10),
                updated_at: 50,
            },
        );
        map.insert(
            201,
            WatchProgressDto {
                kind: WatchProgressKind::Episode,
                item_id: 201,
                position_secs: 240,
                duration_secs: Some(1200),
                watched: false,
                series_id: Some(10),
                updated_at: 90,
            },
        );
        assert_eq!(series_hero_episode(&seasons, None, &map).map(|(e, p)| (e.virtual_id, p)), Some((201, 240)));
        assert_eq!(series_hero_episode(&seasons, Some(1), &map).map(|(e, p)| (e.virtual_id, p)), Some((102, 180)));
    }

    fn sample_episode(virtual_id: u32, season: u32, episode: u32) -> CatalogEpisodeDto {
        CatalogEpisodeDto {
            virtual_id,
            season,
            episode,
            title: format!("Ep {virtual_id}"),
            plot: None,
            duration: None,
            still: None,
            container_extension: None,
        }
    }

    #[test]
    fn the_code_of_an_episode_stands_once_in_its_title() {
        let mut episode = sample_episode(1, 1, 2);
        for (title, name) in [
            ("Part 2", "Part 2"),
            ("S01E02 - Part 2", "Part 2"),
            ("Show - s01e02: Part 2", "Part 2"),
            ("\u{130}stanbul S01E02 Kap\u{131}", "Kap\u{131}"),
            ("Show S01E02", ""),
            ("S01E03 - Other", "S01E03 - Other"),
        ] {
            episode.title = title.to_string();
            assert_eq!(episode_name(&episode), name, "{title}");
        }
        episode.title = "S01E02 - Part 2".to_string();
        assert_eq!(episode_play_title("Show", &episode), "Show - S01E02 Part 2");
    }

    #[test]
    fn the_next_episode_follows_the_listed_order_over_gaps_and_unordered_numbers() {
        let seasons = vec![
            CatalogSeasonDto {
                season: 2,
                episodes: vec![sample_episode(30, 2, 7), sample_episode(31, 2, 3), sample_episode(32, 2, 9)],
            },
            CatalogSeasonDto { season: 1, episodes: vec![sample_episode(11, 1, 5), sample_episode(12, 1, 1)] },
        ];
        let requests = episode_play_requests("Show", 10, &seasons, &HashMap::new(), true);
        let pairs: Vec<_> = requests
            .iter()
            .filter_map(|r| Some((r.virtual_id()?, r.next_episode.as_ref().and_then(|next| next.virtual_id()))))
            .collect();
        assert_eq!(pairs, [(30, Some(31)), (31, Some(32)), (32, Some(11)), (11, Some(12)), (12, None)]);
    }

    #[test]
    fn episode_requests_chain_to_the_last_episode_with_saved_positions() {
        use shared::model::WatchProgressKind;
        let seasons = vec![
            CatalogSeasonDto { season: 1, episodes: vec![sample_episode(101, 1, 1), sample_episode(102, 1, 2)] },
            CatalogSeasonDto { season: 3, episodes: vec![sample_episode(301, 3, 1)] },
        ];
        let mut progress = HashMap::new();
        progress.insert(
            301,
            WatchProgressDto {
                kind: WatchProgressKind::Episode,
                item_id: 301,
                position_secs: 240,
                duration_secs: Some(1200),
                watched: false,
                series_id: Some(10),
                updated_at: 7,
            },
        );
        let requests = episode_play_requests("Show", 10, &seasons, &progress, true);
        assert_eq!(requests.iter().filter_map(|r| r.virtual_id()).collect::<Vec<_>>(), vec![101, 102, 301]);
        let first = &requests[0];
        assert_eq!(first.next_episode.as_ref().and_then(|r| r.virtual_id()), Some(102));
        assert_eq!(
            first.next_episode.as_ref().and_then(|r| r.next_episode.as_ref()).and_then(|r| r.virtual_id()),
            Some(301)
        );
        let last = first.next_episode.clone().and_then(|r| r.next_episode.clone()).unwrap_or(first.clone());
        assert_eq!(last.next_episode, None);
        // A linked successor starts with an unknown position, so the player reads the stored one.
        assert_eq!(
            last.progress.map(|p| (p.kind, p.item_id, p.series_id, p.start_secs)),
            Some((WatchProgressKind::Episode, 301, Some(10), None))
        );
        assert_eq!(first.next_episode.as_ref().and_then(|r| r.progress.map(|p| p.start_secs)), Some(None));
        // The episode itself keeps the position known when the listing was loaded.
        assert_eq!(requests[2].progress.map(|p| p.start_secs), Some(Some(240)));
        assert_eq!(first.progress.map(|p| p.start_secs), Some(Some(0)));
        let unloaded = episode_play_requests("Show", 10, &seasons, &HashMap::new(), false);
        assert_eq!(unloaded[0].progress.map(|p| p.start_secs), Some(None));
        assert_eq!(episode_play_requests("Show", 10, &[], &progress, true), Vec::new());
    }
}
