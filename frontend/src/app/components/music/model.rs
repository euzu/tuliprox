use shared::model::{
    MusicBulkMetadataRequestDto, MusicBulkMetadataSetDto, MusicHomeDto, MusicPlaylistSourceDto, MusicQueueSourceDto,
    MusicTrackDto, MusicTrackMetadataDto, SortOrder,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use yew::prelude::*;

/// Read-only mode of the music components. The admin music view
/// provides it so stars, ratings, playlists and queue writes stay
/// hidden; playback still runs. Absent means writable.
#[derive(Clone, PartialEq)]
pub struct MusicReadOnlyContext(pub bool);

#[hook]
pub fn use_music_read_only() -> bool { use_context::<MusicReadOnlyContext>().is_some_and(|ctx| ctx.0) }

/// Page size of the infinite-scroll library lists.
pub const LIBRARY_PAGE_LIMIT: usize = 100;
/// Cover size of song and card thumbnails in the browse pages.
pub const COVER_SIZE_SMALL: u32 = 128;
/// Cover size of the large album and playlist cards.
pub const COVER_SIZE_CARD: u32 = 300;
/// Cover size of the detail page heroes.
pub const COVER_SIZE_LARGE: u32 = 600;

/// One top-level section of the music tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MusicSection {
    Home,
    Search,
    Albums,
    Artists,
    Songs,
    Genres,
    Playlists,
    Radio,
}

impl MusicSection {
    pub const ALL: [Self; 8] = [
        Self::Home,
        Self::Search,
        Self::Albums,
        Self::Artists,
        Self::Songs,
        Self::Genres,
        Self::Playlists,
        Self::Radio,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Search => "search",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Songs => "songs",
            Self::Genres => "genres",
            Self::Playlists => "playlists",
            Self::Radio => "radio",
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Home => "LABEL.MUSIC_BROWSE_HOME",
            Self::Search => "LABEL.SEARCH",
            Self::Albums => "LABEL.MUSIC_BROWSE_ALBUMS",
            Self::Artists => "LABEL.MUSIC_BROWSE_ARTISTS",
            Self::Songs => "LABEL.MUSIC_BROWSE_SONGS",
            Self::Genres => "LABEL.MUSIC_GENRES",
            Self::Playlists => "LABEL.PLAYLISTS",
            Self::Radio => "LABEL.MUSIC_RADIO",
        }
    }
}

/// One page of the music tab: a section, or a detail page inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MusicRoute {
    Section(MusicSection),
    Album(String),
    Artist(String),
    Genre(String),
    Playlist(String),
}

impl MusicRoute {
    /// The section the route belongs to, for the sub-navigation highlight.
    pub const fn section(&self) -> MusicSection {
        match self {
            Self::Section(section) => *section,
            Self::Album(_) => MusicSection::Albums,
            Self::Artist(_) => MusicSection::Artists,
            Self::Genre(_) => MusicSection::Genres,
            Self::Playlist(_) => MusicSection::Playlists,
        }
    }

    #[cfg(test)]
    pub fn is_detail(&self) -> bool { !matches!(self, Self::Section(_)) }
}

/// One stack entry. The title feeds the breadcrumbs; section entries
/// keep it empty and take their label from the section instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    pub route: MusicRoute,
    pub title: String,
}

impl RouteEntry {
    pub fn section(section: MusicSection) -> Self { Self { route: MusicRoute::Section(section), title: String::new() } }

    pub fn detail(route: MusicRoute, title: String) -> Self { Self { route, title } }
}

/// The navigation stack of the music tab. The bottom entry is always
/// a section; detail pages stack on top of it. The back button pops
/// one entry, a breadcrumb click truncates to that entry, and a
/// sub-navigation click restarts at the chosen section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteStack {
    entries: Vec<RouteEntry>,
}

impl RouteStack {
    pub fn new(section: MusicSection) -> Self { Self { entries: vec![RouteEntry::section(section)] } }

    pub fn current(&self) -> &MusicRoute {
        static HOME: MusicRoute = MusicRoute::Section(MusicSection::Home);
        self.entries.last().map_or(&HOME, |entry| &entry.route)
    }

    pub fn depth(&self) -> usize { self.entries.len() }

    pub fn entries(&self) -> &[RouteEntry] { &self.entries }

    /// Opens a section as the new root, dropping any detail pages.
    pub fn go_section(&mut self, section: MusicSection) {
        self.entries.clear();
        self.entries.push(RouteEntry::section(section));
    }

    /// Pushes a detail page unless the same route is already current.
    pub fn open(&mut self, entry: RouteEntry) {
        if self.current() != &entry.route {
            self.entries.push(entry);
        }
    }

    /// Pops one entry. Returns false at the section root.
    pub fn back(&mut self) -> bool {
        if self.entries.len() > 1 {
            self.entries.pop();
            true
        } else {
            false
        }
    }

    /// Truncates the stack so the entry at `index` becomes current.
    pub fn jump_to(&mut self, index: usize) {
        if index < self.entries.len() {
            self.entries.truncate(index.saturating_add(1));
        }
    }

    /// Replaces the stack with a snapshot a browser history entry
    /// carried. An empty snapshot keeps the current stack.
    pub fn restore(&mut self, entries: Vec<RouteEntry>) {
        if !entries.is_empty() {
            self.entries = entries;
        }
    }
}

impl Default for RouteStack {
    fn default() -> Self { Self::new(MusicSection::Home) }
}

/// What a back action should do: walk the browser history, which
/// answers with a `popstate` that pops the route, or pop the
/// route stack directly when no pushed entry waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackAction {
    BrowserHistory,
    RouteStack,
}

/// One pushed detail entry: the route it added plus the id of
/// the entry below it. The full stack rebuilds by walking the
/// parent chain back to the root, so stacked detail pages share
/// every prefix entry instead of storing a copy each.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryNode {
    parent: u64,
    entry: RouteEntry,
}

/// Bookkeeping of the browser history entries a detail page
/// pushed. Opening a detail page pushes one entry stamped with
/// the next id and stores one node for it, so a browser arrival
/// restores its destination entry for Back and Forward alike.
/// The root stack rides under its own id: every reset stores
/// the new root under a fresh id that the tab shell stamps on
/// the current browser entry, so an older entry stamped with a
/// retired root id never matches. The first root, before any
/// reset, uses id zero; a back arrival with no music state also
/// lands on the root. Opening a detail after a Back drops the forward
/// branch nodes, because the new browser entry replaces them;
/// an ordinary Back keeps them for Forward. Stack only
/// navigations (section change, breadcrumb jump) forget every
/// node, because their entries can no longer be told apart; the
/// id counter keeps rising, so a stale entry never matches a
/// new node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryBookkeeper {
    pushed: Vec<u64>,
    next_id: u64,
    root_id: u64,
    root: Vec<RouteEntry>,
    nodes: HashMap<u64, HistoryNode>,
    /// Earlier roots a stack only Back rebased away from, kept
    /// only while a Forward node still chains to them.
    bases: HashMap<u64, Vec<RouteEntry>>,
}

impl HistoryBookkeeper {
    pub fn new() -> Self { Self::default() }

    /// Entries pushed for detail pages currently on the stack.
    #[cfg(test)]
    pub fn pushed(&self) -> usize { self.pushed.len() }

    /// Id the current browser entry should carry: the last pushed
    /// detail, or the active root when nothing is pushed.
    pub fn current_id(&self) -> u64 { self.pushed.last().copied().unwrap_or(self.root_id) }

    /// Route entries held across the root and every node. Each
    /// node holds exactly one entry, so the count grows linearly
    /// with the number of pushed detail pages.
    #[cfg(test)]
    pub fn stored_route_count(&self) -> usize {
        self.root.len() + self.nodes.len() + self.bases.values().map(Vec::len).sum::<usize>()
    }

    /// Rebuilds the stack of one entry from its parent chain.
    /// The current root id answers the root stack; an unknown or
    /// retired id answers none.
    fn reconstruct(&self, id: u64) -> Option<Vec<RouteEntry>> {
        if id == self.root_id {
            return if self.root.is_empty() { None } else { Some(self.root.clone()) };
        }
        let mut entries: Vec<RouteEntry> = Vec::new();
        let mut current = id;
        let base = loop {
            if current == self.root_id {
                break &self.root;
            }
            if let Some(base) = self.bases.get(&current) {
                break base;
            }
            let node = self.nodes.get(&current)?;
            entries.push(node.entry.clone());
            current = node.parent;
        };
        entries.reverse();
        let mut stack = base.clone();
        stack.extend(entries);
        Some(stack)
    }

    /// Records one detail opening. Returns the id to stamp on
    /// the history entry when the stack grew past its section.
    /// The new node parents on the entry below it and drops
    /// every node that is not its ancestor, which releases the
    /// forward branch a Back left behind.
    pub fn on_detail_opened(&mut self, depth_before: usize, depth_after: usize, stack: &[RouteEntry]) -> Option<u64> {
        if depth_after <= depth_before || stack.is_empty() {
            return None;
        }
        let last = stack.last()?;
        if self.root.is_empty() {
            self.root = vec![stack[0].clone()];
        }
        let parent = self.pushed.last().copied().unwrap_or(self.root_id);
        let mut ancestors: Vec<u64> = Vec::new();
        let mut current = parent;
        while current != self.root_id {
            ancestors.push(current);
            match self.nodes.get(&current) {
                Some(node) => current = node.parent,
                None => break,
            }
        }
        self.nodes.retain(|id, _| ancestors.contains(id));
        let nodes = &self.nodes;
        self.bases.retain(|base_id, _| nodes.values().any(|node| node.parent == *base_id));
        let id = self.allocate_id();
        self.nodes.insert(id, HistoryNode { parent, entry: last.clone() });
        self.pushed.push(id);
        Some(id)
    }

    /// Records one browser arrival and returns the stack to
    /// restore for its destination entry. An unknown or
    /// forgotten destination restores nothing and the stack
    /// stays, as does an arrival with nothing pushed. An
    /// arrival at the current root id restores the root and
    /// clears the pushed entries, so the next detail opening
    /// starts a fresh branch from the root. A retired root id
    /// restores nothing.
    pub fn on_popstate(&mut self, destination: Option<u64>, _current: &[RouteEntry]) -> Option<Vec<RouteEntry>> {
        match destination {
            Some(id) if id == self.root_id => {
                let snapshot = self.reconstruct(id)?;
                self.pushed.clear();
                Some(snapshot)
            }
            Some(id) => {
                let snapshot = self.reconstruct(id)?;
                match self.pushed.iter().position(|pushed| *pushed == id) {
                    Some(position) => self.pushed.truncate(position + 1),
                    None => self.pushed.push(id),
                }
                Some(snapshot)
            }
            None => {
                if self.pushed.is_empty() {
                    None
                } else {
                    self.pushed.clear();
                    self.reconstruct(self.root_id)
                }
            }
        }
    }

    /// The back action for the in-app back button. With a pushed
    /// entry the browser walk restores the destination through
    /// `on_popstate`.
    pub fn internal_back(&self) -> BackAction {
        if self.pushed.is_empty() {
            BackAction::RouteStack
        } else {
            BackAction::BrowserHistory
        }
    }

    /// Forgets every pushed entry and node after a stack only
    /// navigation (section change, breadcrumb jump, playlist
    /// deletion) and keeps the given stack as the new root.
    /// Returns the fresh root id the caller stamps on the current
    /// browser entry.
    pub fn reset(&mut self, stack: &[RouteEntry]) -> u64 {
        self.pushed.clear();
        self.nodes.clear();
        self.bases.clear();
        self.root = if stack.is_empty() { Vec::new() } else { stack.to_vec() };
        self.root_id = self.allocate_id();
        self.root_id
    }

    /// Moves the root to the shortened stack of an in-app Back
    /// that had no pushed entry, and returns the fresh root id to
    /// stamp on the current browser entry. Forward nodes left by
    /// an earlier browser Back keep their original prefix: the
    /// old root stays as their base until a new detail push drops
    /// that branch.
    pub fn rebase(&mut self, stack: &[RouteEntry]) -> u64 {
        self.pushed.clear();
        let old_id = self.root_id;
        let old_root = std::mem::replace(&mut self.root, stack.to_vec());
        if !old_root.is_empty() && self.nodes.values().any(|node| node.parent == old_id) {
            self.bases.insert(old_id, old_root);
        }
        self.root_id = self.allocate_id();
        self.root_id
    }

    /// Next id from the shared counter; zero stays reserved for
    /// the first root.
    fn allocate_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }
}

/// Maximum queue length a songs double-click builds across pages.
pub const SONGS_QUEUE_CAP: usize = 500;

/// The follow-up queue of a songs double-click: the clicked song
/// and every song after it in the current sort order, capped.
/// `start` is the global offset of the clicked song.
pub fn queue_from_offset(tracks: &[MusicTrackDto], start: usize) -> Vec<MusicTrackDto> {
    tracks.iter().skip(start).take(SONGS_QUEUE_CAP).cloned().collect()
}

/// Server sort ids of the album list with their label keys, in select order.
pub const ALBUM_SORTS: [(&str, &str); 6] = [
    ("name", "LABEL.MUSIC_BROWSE_SORT_NAME"),
    ("artist", "LABEL.MUSIC_BROWSE_SORT_ARTIST"),
    ("year", "LABEL.MUSIC_BROWSE_SORT_YEAR"),
    ("recent", "LABEL.MUSIC_BROWSE_SORT_RECENT"),
    ("frequent", "LABEL.MUSIC_BROWSE_SORT_FREQUENT"),
    ("random", "LABEL.MUSIC_BROWSE_SORT_RANDOM"),
];

/// The label key of an album sort id, or none for an unknown id.
pub fn album_sort_label_key(sort: &str) -> Option<&'static str> {
    ALBUM_SORTS.iter().find(|(id, _)| *id == sort).map(|(_, key)| *key)
}

/// Formats a duration as `m:ss`, or `h:mm:ss` from one hour on. An
/// unknown duration stays empty so table cells stay blank.
pub fn format_duration_secs(duration_secs: Option<u64>) -> String {
    match duration_secs {
        None => String::new(),
        Some(total) => {
            let hours = total / 3600;
            let minutes = (total % 3600) / 60;
            let seconds = total % 60;
            if hours > 0 {
                format!("{hours}:{minutes:02}:{seconds:02}")
            } else {
                format!("{minutes}:{seconds:02}")
            }
        }
    }
}

/// Total duration of a track list in seconds; unknown durations count zero.
#[cfg(test)]
pub fn total_duration_secs(tracks: &[MusicTrackDto]) -> u64 {
    tracks.iter().filter_map(|track| track.duration_secs).sum()
}

/// The `artist - album` subtitle of a track, with missing parts dropped.
pub fn track_subtitle(track: &MusicTrackDto) -> String {
    let artist = track.artist.as_deref().unwrap_or_default();
    let album = track.album.as_deref().unwrap_or_default();
    if artist.is_empty() {
        album.to_string()
    } else if album.is_empty() {
        artist.to_string()
    } else {
        format!("{artist} - {album}")
    }
}

/// One disc of an album track list, in first-seen disc order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscGroup {
    pub disc_no: Option<u32>,
    pub tracks: Vec<MusicTrackDto>,
}

/// Groups tracks by disc number, keeping the order of first
/// appearance and the track order inside each disc.
pub fn group_tracks_by_disc(tracks: &[MusicTrackDto]) -> Vec<DiscGroup> {
    let mut groups: Vec<DiscGroup> = Vec::new();
    for track in tracks {
        match groups.iter_mut().find(|group| group.disc_no == track.disc_no) {
            Some(group) => group.tracks.push(track.clone()),
            None => groups.push(DiscGroup { disc_no: track.disc_no, tracks: vec![track.clone()] }),
        }
    }
    groups
}

/// Whether the list spans more than one disc group.
pub fn spans_multiple_discs(tracks: &[MusicTrackDto]) -> bool { group_tracks_by_disc(tracks).len() > 1 }

/// The cover URLs of a playlist mosaic: the first distinct covers of
/// its tracks, at most `max_covers`.
pub fn mosaic_cover_urls(tracks: &[MusicTrackDto], max_covers: usize) -> Vec<String> {
    let mut covers: Vec<String> = Vec::new();
    for track in tracks {
        if covers.len() >= max_covers {
            break;
        }
        if let Some(url) = track.cover_url.as_ref().filter(|url| !url.is_empty()) {
            if !covers.contains(url) {
                covers.push(url.clone());
            }
        }
    }
    covers
}

/// Bookkeeping of one infinite-scroll list: how many items the
/// loaded pages hold against the server total. The next request
/// starts at the loaded count, so pages never overlap or skip, even
/// when a page comes back short.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageWindow {
    loaded: usize,
    total: Option<usize>,
    ended: bool,
}

impl PageWindow {
    pub fn new() -> Self { Self::default() }

    /// The offset of the next page request.
    pub const fn next_offset(&self) -> usize { self.loaded }

    /// Items loaded so far.
    #[cfg(test)]
    pub const fn loaded(&self) -> usize { self.loaded }

    /// The server total the held pages were read against, once
    /// a page reported one.
    pub fn total(&self) -> Option<usize> { self.total }

    /// Whether more items wait on the server. Before the first page
    /// the total is unknown, so more may exist.
    pub fn has_more(&self) -> bool { !self.ended && self.total.is_none_or(|total| self.loaded < total) }

    /// Whether the next page may load now: nothing is in flight and
    /// the server still holds items.
    pub fn can_load(&self, loading: bool) -> bool { !loading && self.has_more() }

    /// Records one loaded page and returns whether more items remain.
    /// An empty page always ends the list, even when the reported
    /// total still claims items.
    pub fn append(&mut self, page_items: usize, total: usize) -> bool {
        self.loaded = self.loaded.saturating_add(page_items);
        self.total = Some(total);
        if page_items == 0 {
            self.ended = true;
        }
        page_items > 0 && self.has_more()
    }

    /// Drops the loaded pages, for example after a sort change.
    #[cfg(test)]
    pub fn reset(&mut self) { *self = Self::default(); }
}

/// Appends one accepted page to rows shared behind a cell.
/// Offset zero replaces the rows; later offsets extend them in
/// place, so every holder of the cell sees the new page and no
/// loaded row clones on append.
pub fn append_page_shared<T>(existing: &Rc<RefCell<Vec<T>>>, page: Vec<T>, offset: usize) {
    if offset == 0 {
        *existing.borrow_mut() = page;
    } else {
        existing.borrow_mut().extend(page);
    }
}

/// Whether an async playlist edit may still apply its answer:
/// only while the live detail is the very revision the edit
/// submitted against. A page read or another edit that landed
/// meanwhile moved the revision, so the answer reloads instead.
pub fn playlist_edit_still_current(live_revision: Option<u64>, submit_revision: u64) -> bool {
    live_revision == Some(submit_revision)
}

/// Whether a removal answer may still remove its row locally:
/// only while the live detail holds the revision and catalog
/// view the edit submitted against. A retry that loaded rows
/// under a new view at the same revision must not inherit the
/// removal position.
pub fn playlist_edit_still_current_in_view(live: Option<(u64, i64)>, submit_revision: u64, submit_view: i64) -> bool {
    live == Some((submit_revision, submit_view))
}

/// The next version of a shared track row list whose rows
/// mutate in place. The table keys its row cache and its props
/// on the version, so an in-place append or removal rerenders
/// instead of serving the cached rows.
pub fn next_rows_version(current: u64) -> u64 { current.wrapping_add(1) }

/// Advances one shared rows counter in place and answers the
/// new value. Every holder of the counter cell bumps the same
/// cell, so an append and a removal landing back to back still
/// publish distinct versions.
pub fn bump_rows_version(counter: &Cell<u64>) -> u64 {
    let next = next_rows_version(counter.get());
    counter.set(next);
    next
}

/// Whether a finished playlist deletion may change navigation:
/// only while that playlist is still the current route. A user
/// who already left keeps the route they picked.
pub fn playlist_deletion_navigates(current: &MusicRoute, deleted_id: &str) -> bool {
    matches!(current, MusicRoute::Playlist(id) if id == deleted_id)
}

/// Whether a header-only ops answer may keep the loaded rows:
/// only when its catalog view is the view the rows were read
/// against. A rename or visibility change can return a newer
/// view because the server checks the view only for positional
/// edits; keeping the rows then would bind them to a view they
/// never came from.
pub fn playlist_header_keeps_rows(held_view_revision: i64, header_view_revision: i64) -> bool {
    held_view_revision == header_view_revision
}

/// Whether a delayed header answer may replace the header the
/// view holds at completion: only when it is not older than the
/// held revision. A page read that landed meanwhile installs a
/// newer revision, and the older answer must leave it alone.
pub fn playlist_header_applies(held_revision: u64, header_revision: u64) -> bool { header_revision >= held_revision }

/// How many times one list load may restart from offset zero
/// after the server total moved between pages. Past the budget
/// the held list stays stale for a manual retry.
pub const MAX_LIST_PAGE_RESTARTS: u32 = 2;

/// Whether the restart budget of one list load is spent.
pub fn page_restarts_exhausted(restarts_used: u32) -> bool { restarts_used >= MAX_LIST_PAGE_RESTARTS }

/// How one page of an offset-paged list joins the held rows.
/// The first page establishes the list. A later page appends
/// only while the server total still matches the total the held
/// pages came from and the page carries rows: a moved total or
/// an empty page means entries shifted under the offset, so the
/// load restarts from zero instead of marking the shifted list
/// complete. A total that preserves its value while entries
/// swap stays undetectable here and keeps appending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistListPageAction {
    Append,
    Restart,
}

pub fn playlist_list_page_action(
    held_total: Option<usize>,
    page_total: usize,
    page_items: usize,
    offset: usize,
) -> PlaylistListPageAction {
    if offset == 0 {
        return PlaylistListPageAction::Append;
    }
    match held_total {
        Some(total) if total == page_total && page_items > 0 => PlaylistListPageAction::Append,
        _ => PlaylistListPageAction::Restart,
    }
}

/// Whether a later top-tracks page belongs to a different
/// ranking than the held pages. With both ranking tokens known
/// the server token decides: it moves with every play, visibility
/// or credit change behind the ranking, even when the credited
/// total stays the same and no held track reappears on the page.
/// An unknown token (zero, from an older answer) falls back to
/// the credited total and to a held track appearing again. The
/// caller then restarts the top list from offset zero; album
/// paging stays independent and keeps appending.
pub fn top_tracks_page_needs_restart(
    held_revision: u64,
    page_revision: u64,
    held: &[MusicTrackDto],
    held_total: usize,
    page: &[MusicTrackDto],
    page_total: usize,
) -> bool {
    if held_revision != 0 && page_revision != 0 {
        return held_revision != page_revision;
    }
    held_total != page_total || page.iter().any(|track| held.iter().any(|held| held.id == track.id))
}

/// How one fetched playlist page joins the rows already held.
/// Offset zero replaces them; a later page appends only when it
/// carries both revisions of the held rows: the playlist
/// revision and the catalog view revision its visible positions
/// were read against. Any other later page restarts from offset
/// zero, so positional edits never bind a new revision pair to
/// rows of the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistPageAction {
    Replace,
    Append,
    Restart,
}

/// Whether one fetched playlist page joins star
/// reconciliation: only when the loader installs its rows. A
/// page that triggers a restart is discarded, so it clears no
/// confirmed star override; the restart answer reconciles its
/// own rows when it lands.
pub fn playlist_page_reconciles_stars(action: PlaylistPageAction) -> bool {
    matches!(action, PlaylistPageAction::Replace | PlaylistPageAction::Append)
}

pub fn playlist_page_action(
    held_revisions: Option<(u64, i64)>,
    page_revision: u64,
    page_view_revision: i64,
    offset: usize,
) -> PlaylistPageAction {
    if offset == 0 {
        return PlaylistPageAction::Replace;
    }
    match held_revisions {
        Some(held) if held == (page_revision, page_view_revision) => PlaylistPageAction::Append,
        _ => PlaylistPageAction::Restart,
    }
}

/// What a failed-page retry runs: a prefix reload that failed
/// reruns with its original target count; any other failed page
/// reloads at the loaded length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistRetry {
    ReloadPrefix(usize),
    LoadNextPage,
}

pub fn playlist_retry_action(prefix_target: Option<usize>) -> PlaylistRetry {
    match prefix_target {
        Some(count) => PlaylistRetry::ReloadPrefix(count),
        None => PlaylistRetry::LoadNextPage,
    }
}

/// Whether ordinary paging waits behind a failed prefix reload:
/// while its retry is pending, the next page would append to
/// rows the reload replaces, so only the retry may load.
pub fn playlist_paging_blocked(page_failed: bool, prefix_target: Option<usize>) -> bool {
    page_failed && prefix_target.is_some()
}

/// The offset a failed list page retries from: a failed
/// offset-zero restart recovery retries from zero, because the
/// held prefix belongs to the shifted list; any other failed
/// page retries at the loaded length.
pub fn failed_restart_retry_offset(restart_failed: bool, loaded: usize) -> usize {
    if restart_failed {
        0
    } else {
        loaded
    }
}

/// Whether automatic paging waits behind a failed restart: the
/// next page would append to a stale prefix the restart
/// replaces, so only the offset-zero retry may load.
pub fn paging_blocked_by_failed_restart(restart_failed: bool) -> bool { restart_failed }

/// Whether a failed page keeps the failed-restart state pending:
/// a failure at offset zero is a failed restart recovery (or a
/// failed first load), and a failure while a restart was already
/// pending keeps it pending. Only a success clears the state, so
/// a repeated failure can never turn the next retry into an
/// append past the stale prefix.
pub fn failed_page_keeps_restart_pending(restart_failed: bool, fetch_offset: usize) -> bool {
    restart_failed || fetch_offset == 0
}

/// The next artist page to load as `(top_offset, albums_offset,
/// advance_top_tracks)`, or none when nothing remains to load.
/// While a top-track restart is pending only the album list may
/// page: the top page of that answer stays out of the stale top
/// list until the restart retry succeeds, so the returned flag
/// is false and the caller keeps the held top tracks untouched.
pub fn artist_next_page(
    top_loaded: usize,
    top_total: usize,
    albums_loaded: usize,
    albums_total: usize,
    top_restart_failed: bool,
) -> Option<(usize, usize, bool)> {
    let albums_remain = albums_loaded < albums_total;
    if top_restart_failed {
        return albums_remain.then_some((top_loaded, albums_loaded, false));
    }
    let top_remain = top_loaded < top_total;
    (top_remain || albums_remain).then_some((top_loaded, albums_loaded, true))
}

/// Whether the top tracks of one fetched artist page join star
/// reconciliation: only when this answer installs them. Offset
/// zero replaces the held list and an advancing later page
/// appends; a discarded page reconciles nothing. Album paging
/// past a failed top-track restart discards its top page, and a
/// page that triggers a restart keeps the held tracks until the
/// restart answer lands and reconciles its own.
pub fn artist_page_reconciles_top_tracks(
    advance_top: bool,
    top_offset: usize,
    albums_offset: usize,
    top_restart: bool,
) -> bool {
    (top_offset == 0 && albums_offset == 0) || (advance_top && !top_restart)
}

/// The revision one playlist carries in a playlist list, for
/// binding an add-to-playlist retry to the refreshed list.
pub fn playlist_revision_in(list: &[shared::model::MusicPlaylistDto], playlist_id: &str) -> Option<u64> {
    list.iter().find(|playlist| playlist.id == playlist_id).map(|playlist| playlist.revision)
}

/// The page window after one accepted page. Offset zero restarts
/// the window from empty before counting the new page; later
/// offsets keep counting from the loaded pages.
pub fn paged_window(window: &PageWindow, page_items: usize, total: usize, offset: usize) -> PageWindow {
    let mut next = if offset == 0 { PageWindow::new() } else { window.clone() };
    next.append(page_items, total);
    next
}

/// The page count of a paged table: zero items stay at zero pages.
pub fn page_count(total_items: u64, page_size: u16) -> u32 {
    if total_items == 0 || page_size == 0 {
        return 0;
    }
    let page_size = u64::from(page_size);
    (total_items.div_ceil(page_size)).min(u64::from(u32::MAX)) as u32
}

/// The 0-based offset of a 1-based page number.
pub fn page_offset(page: u32, page_size: u16) -> usize {
    (u64::from(page.saturating_sub(1)) * u64::from(page_size)) as usize
}

/// The request identity of the rows a paged songs table shows: the
/// page, page size, and sort that loaded them. Row numbers and
/// playback offsets derive from this key, never from the page the
/// user has since selected, so rows from one page can never be
/// numbered or played as another page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPageKey {
    pub page: u32,
    pub page_size: u16,
    pub sort: String,
}

impl LoadedPageKey {
    /// Whether the key belongs to the given request triple.
    pub fn matches(&self, page: u32, page_size: u16, sort: &str) -> bool {
        self.page == page && self.page_size == page_size && self.sort == sort
    }

    /// The shown number of the first row of the loaded page.
    pub fn first_number(&self) -> usize { page_offset(self.page, self.page_size) + 1 }

    /// The offset of a global song offset inside the loaded page,
    /// clamped to the page start for offsets before the page.
    pub fn offset_in_page(&self, offset: usize) -> usize {
        offset.saturating_sub(page_offset(self.page, self.page_size))
    }
}

/// Generation guard of the debounced search: every new request
/// takes the next generation, and only the latest generation may
/// apply its result, so a slow earlier answer never overwrites a
/// newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchGuard {
    generation: u64,
}

impl SearchGuard {
    pub const fn new() -> Self { Self { generation: 0 } }

    /// Takes the next generation for a new request.
    pub fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    /// Whether `generation` still belongs to the latest request.
    pub const fn is_current(&self, generation: u64) -> bool { generation != 0 && generation == self.generation }

    /// Invalidates every in-flight request, for example on a cleared query.
    pub fn invalidate(&mut self) { self.begin(); }
}

/// What a songs page change does next: show the newly selected
/// page, or load the selected one again when its last load failed
/// and the page number did not move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageChangeAction {
    Select(u32),
    Retry,
}

/// Maps a page selection against the selected page and its failed
/// state. Reselecting the failed page retries the load, because
/// the request effect would not run for an unchanged page.
pub fn page_change_action(selected_page: u32, failed: bool, next_page: u32) -> PageChangeAction {
    if failed && next_page == selected_page {
        PageChangeAction::Retry
    } else {
        PageChangeAction::Select(next_page)
    }
}

/// The sort indicator of the songs table for one server sort: the
/// artist column for the artist sort, the title column otherwise.
/// The server sorts ascending, so the indicator stays ascending
/// while its column follows the sort the rows were loaded with.
pub fn song_sort_state(sort: &str, artist_column: usize, title_column: usize) -> Option<(usize, SortOrder)> {
    let column = if sort == "artist" { artist_column } else { title_column };
    Some((column, SortOrder::Asc))
}

/// Optimistic star overlays on top of the server values: a toggle
/// flips the shown state at once, confirm keeps the confirmed value
/// until the DTO reflects it, and rollback returns to the last
/// confirmed value after a failed request. Confirmed and shown
/// state stay separate, so a rollback never restores an optimistic
/// value no write confirmed. One toggle per item runs at a time,
/// and each item carries a generation, so a slow older answer
/// never overwrites a newer toggle of the same item.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StarOverrides {
    values: HashMap<String, bool>,
    confirmed: HashMap<String, bool>,
    generations: HashMap<String, u64>,
    pending: HashMap<String, u64>,
    write_revision: u64,
    write_revisions: HashMap<String, u64>,
}

impl StarOverrides {
    #[cfg(test)]
    pub fn new() -> Self { Self::default() }

    /// The shown star state of one item.
    pub fn effective(&self, id: &str, server_starred: bool) -> bool {
        self.values.get(id).copied().unwrap_or(server_starred)
    }

    /// Sets the shown state of one item, for example after a server answer.
    pub fn set(&mut self, id: &str, starred: bool) { self.values.insert(id.to_string(), starred); }

    /// Keeps a server-confirmed value visible. The DTO still holds
    /// the old state until it reloads, so clearing here would flip
    /// the shown state back and repeat the same request next time.
    /// The value also becomes the rollback target of later toggles.
    pub fn confirm(&mut self, id: &str, starred: bool) {
        self.confirmed.insert(id.to_string(), starred);
        self.set(id, starred);
    }

    /// The last server-confirmed value of one item, if any write
    /// confirmed one. A failed toggle restores exactly this state.
    #[cfg(test)]
    pub fn confirmed_value(&self, id: &str) -> Option<bool> { self.confirmed.get(id).copied() }

    /// Restores the last confirmed state after a failed toggle:
    /// the confirmed overlay when one exists, no overlay (the
    /// server value) otherwise. An unconfirmed optimistic value
    /// never becomes the restore target.
    pub fn restore(&mut self, id: &str) {
        match self.confirmed.get(id).copied() {
            Some(value) => {
                self.values.insert(id.to_string(), value);
            }
            None => {
                self.values.remove(id);
            }
        }
    }

    /// Whether a toggle write of one item is still in flight.
    #[cfg(test)]
    pub fn is_pending(&self, id: &str) -> bool { self.pending.contains_key(id) }

    /// The current local-write revision: every toggle start and
    /// every applied settle advances it. A fetch records the
    /// revision at its start, so a reconcile can tell a write that
    /// raced the fetch from one the fetch already saw.
    pub fn write_revision(&self) -> u64 { self.write_revision }

    /// Records one local write event of one item at the next
    /// write revision.
    fn record_write(&mut self, id: &str) {
        self.write_revision = self.write_revision.wrapping_add(1).max(1);
        let revision = self.write_revision;
        self.write_revisions.insert(id.to_string(), revision);
    }

    /// Starts one optimistic toggle: flips the shown state and
    /// marks the item in flight. Returns none while another write
    /// of the same item runs, so same-item toggles serialize and
    /// every completion settles against a fresh confirmed state.
    pub fn begin_toggle(&mut self, id: &str, optimistic: bool) -> Option<u64> {
        if self.pending.contains_key(id) {
            return None;
        }
        let generation = self.next_generation(id);
        self.pending.insert(id.to_string(), generation);
        self.record_write(id);
        self.set(id, optimistic);
        Some(generation)
    }

    /// Takes the next generation of one item for a new toggle.
    pub fn next_generation(&mut self, id: &str) -> u64 {
        let next = self.generations.get(id).copied().unwrap_or(0).wrapping_add(1).max(1);
        self.generations.insert(id.to_string(), next);
        next
    }

    /// Whether a completion still belongs to the latest toggle
    /// of one item.
    pub fn is_current_generation(&self, id: &str, generation: u64) -> bool {
        generation != 0 && self.generations.get(id).copied() == Some(generation)
    }

    /// Confirms one item only while its generation is current, so
    /// an older answer cannot overwrite a newer toggle. A settling
    /// generation also clears the in-flight mark of the item.
    /// Returns whether the entry applied.
    pub fn confirm_if_current(&mut self, id: &str, generation: u64, starred: bool) -> bool {
        if self.is_current_generation(id, generation) {
            if self.pending.get(id).copied() == Some(generation) {
                self.pending.remove(id);
            }
            self.record_write(id);
            self.confirm(id, starred);
            true
        } else {
            false
        }
    }

    /// Restores one item to its last confirmed state only while
    /// its generation is current, and clears the in-flight mark.
    /// Returns whether the entry applied.
    pub fn restore_if_current(&mut self, id: &str, generation: u64) -> bool {
        if self.is_current_generation(id, generation) {
            if self.pending.get(id).copied() == Some(generation) {
                self.pending.remove(id);
            }
            self.record_write(id);
            self.restore(id);
            true
        } else {
            false
        }
    }

    /// Reconciles the overlays with one freshly fetched DTO list.
    /// An item with a write in flight keeps its optimistic value
    /// and rollback target. Every other listed item drops its
    /// overlay, so the fresh DTO wins: a confirmed value the DTO
    /// now shows needs no overlay, and a stale confirmed value
    /// from another client no longer masks the DTO. Items absent
    /// from the list keep their overlay. Callers run this only on
    /// a newly accepted fetch result, never on a rerender with
    /// the same DTOs, so a confirmed value stays visible over a
    /// stale DTO until fresh data arrives. This entry point has
    /// no fetch start to compare against, so it accepts the
    /// server value for every settled item.
    pub fn reconcile_fresh(&mut self, fresh: &[(String, bool)]) {
        let revision = self.write_revision;
        self.reconcile_fresh_at(fresh, revision);
    }

    /// Reconciles the overlays with the DTO list of one accepted
    /// fetch that recorded `fetch_revision` at its start. An item
    /// whose last write started or settled after that revision
    /// keeps its overlay, because the fetched DTO can predate the
    /// write; every other listed item accepts the server value.
    pub fn reconcile_fresh_at(&mut self, fresh: &[(String, bool)], fetch_revision: u64) {
        for (id, _) in fresh {
            if self.pending.contains_key(id.as_str()) {
                continue;
            }
            if self.write_revisions.get(id.as_str()).copied().unwrap_or(0) > fetch_revision {
                continue;
            }
            self.confirmed.remove(id.as_str());
            self.values.remove(id.as_str());
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool { self.values.is_empty() }
}

/// The live owner of one `StarOverrides` map. Every update mutates
/// the cell synchronously, so a toggle, its settle and a fetch
/// reconcile always act on the newest state, never on a render
/// snapshot. Renders read `snapshot`, fetches read
/// `write_revision` from the cell at dispatch time.
#[derive(Debug, Default)]
pub struct StarOwnerCell {
    overrides: std::cell::RefCell<StarOverrides>,
}

impl StarOwnerCell {
    pub fn new() -> Self { Self::default() }

    /// A copy of the current overrides for one render.
    pub fn snapshot(&self) -> StarOverrides { self.overrides.borrow().clone() }

    /// The live write revision, read at fetch dispatch time.
    pub fn write_revision(&self) -> u64 { self.overrides.borrow().write_revision() }

    /// Runs one update against the live overrides and reports
    /// whether the entry applied.
    pub fn apply(&self, update: &dyn Fn(&mut StarOverrides) -> bool) -> bool {
        update(&mut self.overrides.borrow_mut())
    }
}

/// The shuffle seed of one source play: the chosen seed for a
/// shuffled play, none for an ordered one. The server shuffles
/// its expansion with the seed, so no track list travels.
pub fn shuffle_seed_for(shuffle: bool, seed: u64) -> Option<u64> { shuffle.then_some(seed) }

/// One queue source descriptor for a server-side play or append.
pub fn queue_source(
    source: &str,
    id: &str,
    start_index: Option<usize>,
    shuffle_seed: Option<u64>,
) -> MusicQueueSourceDto {
    MusicQueueSourceDto { source: source.to_string(), id: id.to_string(), start_index, shuffle_seed }
}

/// One playlist source descriptor for a server-side append.
pub fn playlist_source(source: &str, id: &str) -> MusicPlaylistSourceDto {
    MusicPlaylistSourceDto { source: source.to_string(), id: id.to_string() }
}

/// A shuffled copy of a track list. The seed keeps the order stable
/// for one call site and testable; seeds of zero take a fixed nonzero
/// mixer constant so the sequence never degenerates.
#[cfg(test)]
pub fn shuffled_tracks(tracks: &[MusicTrackDto], mut seed: u64) -> Vec<MusicTrackDto> {
    let mut shuffled = tracks.to_vec();
    if shuffled.len() < 2 {
        return shuffled;
    }
    if seed == 0 {
        seed = 0x9E37_79B9_7F4A_7C15;
    }
    let mut next = move || {
        // xorshift64star step
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    for index in (1..shuffled.len()).rev() {
        let other = (next() % (index as u64 + 1)) as usize;
        shuffled.swap(index, other);
    }
    shuffled
}

/// Whether the home aggregation holds any music at all.
pub fn home_has_music(home: &MusicHomeDto) -> bool {
    !home.quick_picks.is_empty()
        || !home.listen_again.is_empty()
        || !home.forgotten_favourites.is_empty()
        || !home.recently_added.is_empty()
        || !home.genres.is_empty()
}

/// Deterministic hue of a generated cover for one entity id:
/// an FNV-1a hash of the id bytes folded into the color wheel.
/// The same id always yields the same hue in both themes.
#[must_use]
pub fn generated_cover_hue(id: &str) -> u16 {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    (hash % 360) as u16
}

/// Initials of a generated cover: the first letter of each of
/// the first two words of the name, uppercased. A name without
/// words shows a question mark.
#[must_use]
pub fn generated_cover_initials(name: &str) -> String {
    let mut initials = String::new();
    for word in name.split_whitespace().take(2) {
        if let Some(first) = word.chars().next() {
            initials.extend(first.to_uppercase());
        }
    }
    if initials.is_empty() {
        "?".to_string()
    } else {
        initials
    }
}

/// One generated cover: a theme-safe background hue plus the
/// initials shown over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedCover {
    pub hue: u16,
    pub initials: String,
}

/// The generated cover for one album, artist or track without
/// artwork. The hue derives from the entity id, the initials
/// from its display name.
#[must_use]
pub fn generated_cover(id: &str, name: &str) -> GeneratedCover {
    GeneratedCover { hue: generated_cover_hue(id), initials: generated_cover_initials(name) }
}

/// Whether the user has a play history behind the home shelves.
pub fn home_has_history(home: &MusicHomeDto) -> bool {
    !home.quick_picks.is_empty() || !home.listen_again.is_empty() || !home.forgotten_favourites.is_empty()
}

/// The shared value of one bulk-edit field, or its mixed state
/// when the selected tracks disagree. Mixed fields stay untouched
/// until the user edits them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkFieldState<T> {
    Common(Option<T>),
    Mixed,
}

impl<T> BulkFieldState<T> {
    /// The common value, or `None` for the mixed state.
    #[must_use]
    pub fn common(&self) -> Option<&T> {
        match self {
            Self::Common(value) => value.as_ref(),
            Self::Mixed => None,
        }
    }

    #[must_use]
    pub fn is_mixed(&self) -> bool { matches!(self, Self::Mixed) }
}

fn bulk_state<T: Clone + PartialEq>(values: &[Option<T>]) -> BulkFieldState<T> {
    match values.split_first() {
        None => BulkFieldState::Common(None),
        Some((first, rest)) if rest.iter().all(|value| value == first) => BulkFieldState::Common(first.clone()),
        Some(_) => BulkFieldState::Mixed,
    }
}

/// Common or mixed state of the artist field over effective
/// metadata DTOs.
#[must_use]
pub fn bulk_artist_state(items: &[MusicTrackMetadataDto]) -> BulkFieldState<String> {
    bulk_state(&items.iter().map(|item| item.artist.clone()).collect::<Vec<_>>())
}

/// Common or mixed state of the album artist field.
#[must_use]
pub fn bulk_album_artist_state(items: &[MusicTrackMetadataDto]) -> BulkFieldState<String> {
    bulk_state(&items.iter().map(|item| item.album_artist.clone()).collect::<Vec<_>>())
}

/// Common or mixed state of the album field.
#[must_use]
pub fn bulk_album_state(items: &[MusicTrackMetadataDto]) -> BulkFieldState<String> {
    bulk_state(&items.iter().map(|item| item.album.clone()).collect::<Vec<_>>())
}

/// Common or mixed state of the genre list field.
#[must_use]
pub fn bulk_genres_state(items: &[MusicTrackMetadataDto]) -> BulkFieldState<Vec<String>> {
    bulk_state(&items.iter().map(|item| Some(item.genres.clone())).collect::<Vec<_>>())
}

/// Common or mixed state of the year field.
#[must_use]
pub fn bulk_year_state(items: &[MusicTrackMetadataDto]) -> BulkFieldState<u32> {
    bulk_state(&items.iter().map(|item| item.year).collect::<Vec<_>>())
}

/// Edited bulk values. A present field sets that value on every
/// selected track; an absent field stays untouched. A field the
/// user edited down to empty lands in `clear_fields` instead, so
/// the stored override is removed rather than kept. An edited
/// empty genre list clears the genre override the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkMetadataEdits {
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub genres: Option<Vec<String>>,
    pub year: Option<u32>,
    pub clear_fields: Vec<String>,
    pub renumber_by_filename: bool,
}

/// Builds the bulk request from the selection and the edited
/// fields. Untouched (absent) fields never enter the request, so
/// mixed values survive the save.
#[must_use]
pub fn build_bulk_request(ids: &[String], edits: &BulkMetadataEdits) -> MusicBulkMetadataRequestDto {
    let mut clear: Vec<String> = Vec::new();
    for field in &edits.clear_fields {
        if !clear.contains(field) {
            clear.push(field.clone());
        }
    }
    let genres = match &edits.genres {
        Some(values) if values.is_empty() => {
            if !clear.iter().any(|field| field == "genre") {
                clear.push("genre".to_string());
            }
            None
        }
        other => other.clone(),
    };
    MusicBulkMetadataRequestDto {
        ids: ids.to_vec(),
        set: MusicBulkMetadataSetDto {
            title: None,
            artist: edits.artist.clone(),
            album_artist: edits.album_artist.clone(),
            album: edits.album.clone(),
            genres,
            year: edits.year,
            track: None,
            disc: None,
        },
        clear,
        renumber_by_filename: edits.renumber_by_filename,
    }
}

#[cfg(test)]
#[path = "model.test.rs"]
mod tests;
