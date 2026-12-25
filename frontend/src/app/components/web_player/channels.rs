use crate::app::components::playlist::{local_offset_secs, EpgGridModel, ModelRef};
use shared::model::{
    PlayerFavouritesPageDto, UserLiveChannelDto, UserLiveGroupDto, UserLiveGuideChannelDto, UserLivePageDto,
};
use std::rc::Rc;
use yew::Reducible;

/// Identifies all channels, the user's live favourites list, or one named live group.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum LiveGroup {
    All,
    Favourites,
    Named(Rc<str>),
}

impl LiveGroup {
    pub fn key(&self) -> String {
        match self {
            // Stored keys are `group:<name>`, so a group that is really named like
            // one of these markers never shares a key with them.
            Self::All => "__all__".to_string(),
            Self::Favourites => "__favourites__".to_string(),
            Self::Named(name) => format!("group:{name}"),
        }
    }
}

/// Channel count over all groups, for the "All" entry of the group list.
pub(super) fn total_live_count(groups: &[UserLiveGroupDto]) -> usize {
    groups.iter().fold(0usize, |acc, group| acc.saturating_add(group.channel_count))
}

/// Keeps the items whose name contains the search text, ignoring case. A blank text keeps every item.
pub(super) fn search_in_page(
    mut page: UserLivePageDto<UserLiveChannelDto>,
    search: Option<&str>,
) -> UserLivePageDto<UserLiveChannelDto> {
    let needle = search.map(str::trim).filter(|text| !text.is_empty()).map(str::to_lowercase);
    if let Some(needle) = needle {
        page.items.retain(|item| item.name.to_lowercase().contains(&needle));
    }
    page
}

pub(super) const fn show_favourites_group(live_favourites_count: usize) -> bool { live_favourites_count > 0 }

pub(super) fn initial_live_group(live_favourites_count: usize, groups: &[UserLiveGroupDto]) -> Option<LiveGroup> {
    if groups.is_empty() {
        return None;
    }
    if show_favourites_group(live_favourites_count) {
        Some(LiveGroup::Favourites)
    } else {
        groups.first().map(|group| LiveGroup::Named(Rc::from(group.name.as_str())))
    }
}

/// Direction of a channel step through the loaded list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelStep {
    /// `PageUp`: the entry before the current one.
    Up,
    /// `PageDown`: the entry after the current one.
    Down,
}

/// Index one step from `current` in a list of `len`, wrapping at both ends.
pub(super) fn channel_step_index(current: Option<usize>, len: usize, step: ChannelStep) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current.filter(|index| *index < len) {
        Some(index) => Some(match step {
            ChannelStep::Up => (index + len - 1) % len,
            ChannelStep::Down => (index + 1) % len,
        }),
        None => Some(match step {
            ChannelStep::Up => len - 1,
            ChannelStep::Down => 0,
        }),
    }
}

/// The channel one step from `current_id` among the loaded channels, if any.
pub(super) fn channel_stepped(
    items: &[Rc<UserLiveChannelDto>],
    current_id: Option<u32>,
    step: ChannelStep,
) -> Option<Rc<UserLiveChannelDto>> {
    let current = current_id.and_then(|id| items.iter().position(|channel| channel.virtual_id == id));
    channel_step_index(current, items.len(), step).map(|index| Rc::clone(&items[index]))
}

pub(super) fn favourites_page_to_live_page(page: PlayerFavouritesPageDto) -> UserLivePageDto<UserLiveChannelDto> {
    let items = page
        .items
        .into_iter()
        .map(|item| UserLiveChannelDto {
            virtual_id: item.virtual_id,
            name: item.name,
            channel_no: 0,
            logo: item.logo,
            group: item.group,
            epg_channel_id: None,
            has_catchup: false,
            catchup_days: None,
        })
        .collect();
    UserLivePageDto { items, next_offset: page.next_offset }
}

/// Unix seconds of the first and last moment the guide shows.
pub(super) type GuideWindow = (i64, i64);

/// The channels of the open group with their programmes, as the guide grid draws them.
#[derive(Clone, PartialEq)]
pub(super) struct Guide {
    pub model: ModelRef,
    pub visible: Rc<Vec<usize>>,
}

impl Guide {
    fn new((from, to): GuideWindow) -> Self {
        Self { model: ModelRef(Rc::new(EpgGridModel::for_window(from, to))), visible: Rc::default() }
    }

    fn with_page(&self, page: &[UserLiveGuideChannelDto]) -> Self {
        let model = self.model.0.with_page(page, local_offset_secs);
        Self { visible: Rc::new((0..model.channels.len()).collect()), model: ModelRef(Rc::new(model)) }
    }
}

/// The channels of the open group, as far as they are loaded. At most one page is on its way.
#[derive(Clone, Default, PartialEq)]
pub(super) struct ChannelList {
    pub group: Option<LiveGroup>,
    /// Search text of the open list; survives a change of group.
    pub search: Option<String>,
    pub items: Vec<Rc<UserLiveChannelDto>>,
    /// Set while the group is open with its programmes.
    pub guide: Option<Guide>,
    next_offset: Option<usize>,
    /// Offset of the page on its way.
    loading: Option<usize>,
    pub failed: bool,
    /// Grows with every opened group or new search, so a late page of an older request is recognized.
    serial: u32,
}

/// A page the view has to ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PageRequest {
    pub serial: u32,
    pub group: LiveGroup,
    pub search: Option<String>,
    pub offset: usize,
    pub window: Option<GuideWindow>,
}

pub(super) enum Page {
    Channels(UserLivePageDto<UserLiveChannelDto>),
    Guide(UserLivePageDto<UserLiveGuideChannelDto>),
}

pub(super) enum ChannelAction {
    /// Opens a group, with programmes when there is a window for them.
    Open(LiveGroup, Option<GuideWindow>),
    /// Shows another day of the open guide: the group starts over with this window.
    Day(GuideWindow),
    /// Filters the open list by a new search text: the list starts over with it.
    Search(Option<String>),
    /// The end of the list is in view.
    More,
    /// Asks again after a failure.
    Retry,
    Loaded(u32, Page),
    Failed(u32),
}

fn channel_of(row: UserLiveGuideChannelDto) -> UserLiveChannelDto {
    UserLiveChannelDto {
        virtual_id: row.virtual_id,
        name: row.name,
        channel_no: row.channel_no,
        logo: row.logo,
        group: row.group,
        epg_channel_id: row.epg_channel_id,
        has_catchup: row.has_catchup,
        catchup_days: row.catchup_days,
    }
}

impl ChannelList {
    pub fn request(&self) -> Option<PageRequest> {
        let (group, offset) = self.group.clone().zip(self.loading)?;
        let window = self.guide.as_ref().map(|guide| (guide.model.0.start, guide.model.0.stop));
        Some(PageRequest { serial: self.serial, group, search: self.search.clone(), offset, window })
    }

    pub const fn is_loading(&self) -> bool { self.loading.is_some() }

    /// Offset of the next page while it can be asked for.
    pub fn more(&self) -> Option<usize> { self.next_offset.filter(|_| self.loading.is_none() && !self.failed) }

    fn add(&mut self, page: Page) {
        self.loading = None;
        match page {
            Page::Channels(page) => {
                self.items.extend(page.items.into_iter().map(Rc::new));
                self.next_offset = page.next_offset;
            }
            Page::Guide(page) => {
                self.guide = self.guide.as_ref().map(|guide| guide.with_page(&page.items));
                self.items.extend(page.items.into_iter().map(channel_of).map(Rc::new));
                self.next_offset = page.next_offset;
            }
        }
    }
}

impl Reducible for ChannelList {
    type Action = ChannelAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        match action {
            ChannelAction::Open(group, window) => {
                if self.group.as_ref() == Some(&group) && self.guide.is_some() == window.is_some() {
                    return self;
                }
                let (serial, guide, search) =
                    (self.serial.wrapping_add(1), window.map(Guide::new), self.search.clone());
                Rc::new(Self { group: Some(group), guide, loading: Some(0), serial, search, ..Self::default() })
            }
            ChannelAction::Day(window) => {
                let Some(group) = self.group.clone() else { return self };
                if self.guide.is_none() {
                    return self;
                }
                let serial = self.serial.wrapping_add(1);
                Rc::new(Self {
                    group: Some(group),
                    search: self.search.clone(),
                    guide: Some(Guide::new(window)),
                    loading: Some(0),
                    serial,
                    ..Self::default()
                })
            }
            ChannelAction::Search(search) => {
                if self.search == search {
                    return self;
                }
                let serial = self.serial.wrapping_add(1);
                let guide = self.guide.as_ref().map(|guide| Guide::new((guide.model.0.start, guide.model.0.stop)));
                Rc::new(Self {
                    group: self.group.clone(),
                    search,
                    guide,
                    loading: self.group.as_ref().map(|_| 0),
                    serial,
                    ..Self::default()
                })
            }
            ChannelAction::More => match self.more() {
                Some(offset) => Rc::new(Self { loading: Some(offset), ..(*self).clone() }),
                None => self,
            },
            ChannelAction::Retry if self.failed => {
                let offset = self.next_offset.unwrap_or_default();
                Rc::new(Self { loading: Some(offset), failed: false, ..(*self).clone() })
            }
            ChannelAction::Loaded(serial, page) if serial == self.serial => {
                let mut list = (*self).clone();
                list.add(page);
                Rc::new(list)
            }
            ChannelAction::Failed(serial) if serial == self.serial => {
                Rc::new(Self { loading: None, failed: true, ..(*self).clone() })
            }
            ChannelAction::Retry | ChannelAction::Loaded(..) | ChannelAction::Failed(_) => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{PlayerFavouriteItemDto, PlayerFavouriteKind};

    fn named(name: &str) -> LiveGroup { LiveGroup::Named(name.into()) }

    fn page(ids: std::ops::Range<u32>, next_offset: Option<usize>) -> Page {
        let channel = |virtual_id: u32| UserLiveChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
            catchup_days: None,
        };
        Page::Channels(UserLivePageDto { items: ids.map(channel).collect(), next_offset })
    }

    fn after(list: ChannelList, actions: Vec<ChannelAction>) -> ChannelList {
        (*actions.into_iter().fold(Rc::new(list), Reducible::reduce)).clone()
    }

    fn ids(list: &ChannelList) -> Vec<u32> { list.items.iter().map(|channel| channel.virtual_id).collect() }

    #[test]
    fn pages_follow_each_other_one_at_a_time() {
        let list = after(ChannelList::default(), vec![ChannelAction::Open(named("News"), None), ChannelAction::More]);
        assert_eq!(
            list.request(),
            Some(PageRequest { serial: 1, group: named("News"), search: None, offset: 0, window: None })
        );

        let list = after(list, vec![ChannelAction::Loaded(1, page(1..3, Some(2)))]);
        assert_eq!((list.request(), list.more()), (None, Some(2)));

        let list = after(list, vec![ChannelAction::More, ChannelAction::More]);
        assert_eq!(list.request().map(|request| request.offset), Some(2));

        let list = after(list, vec![ChannelAction::Loaded(1, page(3..4, None)), ChannelAction::More]);
        assert_eq!((ids(&list), list.request()), (vec![1, 2, 3], None));
    }

    #[test]
    fn the_late_page_of_another_group_is_dropped() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open(named("News"), None),
                ChannelAction::Open(named("Sport"), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Failed(1),
            ],
        );
        assert_eq!((ids(&list), list.failed), (vec![], false));
        assert_eq!(
            list.request(),
            Some(PageRequest { serial: 2, group: named("Sport"), search: None, offset: 0, window: None })
        );
    }

    #[test]
    fn a_failed_page_is_asked_for_again_only_on_request() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open(named("News"), None),
                ChannelAction::Loaded(1, page(1..3, Some(2))),
                ChannelAction::More,
                ChannelAction::Failed(1),
                ChannelAction::More,
            ],
        );
        assert_eq!((list.failed, list.request()), (true, None));

        let list = after(list, vec![ChannelAction::Retry]);
        assert_eq!((ids(&list), list.request().map(|request| request.offset)), (vec![1, 2], Some(2)));
    }

    #[test]
    fn opening_the_open_group_again_keeps_its_channels() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open(named("News"), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Open(named("News"), None),
            ],
        );
        assert_eq!((ids(&list), list.request()), (vec![1, 2], None));
    }

    #[test]
    fn the_guide_grows_page_by_page_and_opens_the_group_again() {
        let row = |virtual_id: u32| {
            UserLiveGuideChannelDto::from_channel(
                UserLiveChannelDto {
                    virtual_id,
                    name: format!("Channel {virtual_id}"),
                    channel_no: virtual_id,
                    logo: String::new(),
                    group: "News".to_string(),
                    epg_channel_id: None,
                    has_catchup: false,
                    catchup_days: None,
                },
                Vec::new(),
            )
        };
        let rows = |ids: std::ops::Range<u32>, next_offset| {
            Page::Guide(UserLivePageDto { items: ids.map(row).collect(), next_offset })
        };
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open(named("News"), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Open(named("News"), Some((0, 7200))),
            ],
        );
        assert_eq!((ids(&list), list.request().map(|request| request.window)), (vec![], Some(Some((0, 7200)))));

        let list = after(
            list,
            vec![
                ChannelAction::Loaded(2, rows(1..3, Some(2))),
                ChannelAction::More,
                ChannelAction::Loaded(2, rows(3..4, None)),
            ],
        );
        let guide = list.guide.as_ref().expect("guide");
        assert_eq!((ids(&list), guide.model.0.channels.len(), guide.visible.len()), (vec![1, 2, 3], 3, 3));
    }

    #[test]
    fn another_guide_day_starts_the_group_over_and_drops_late_pages() {
        let list = after(
            ChannelList::default(),
            vec![ChannelAction::Open(named("News"), Some((0, 7200))), ChannelAction::Loaded(1, page(1..3, None))],
        );
        let list = after(list, vec![ChannelAction::Day((-86_400, -79_200))]);
        assert_eq!(
            list.request(),
            Some(PageRequest {
                serial: 2,
                group: named("News"),
                search: None,
                offset: 0,
                window: Some((-86_400, -79_200))
            })
        );
        assert_eq!(ids(&list), Vec::<u32>::new());

        let list = after(list, vec![ChannelAction::Loaded(1, page(1..3, None))]);
        assert_eq!(ids(&list), Vec::<u32>::new(), "the late page of the old day is dropped");

        let channels_only = after(ChannelList::default(), vec![ChannelAction::Open(named("News"), None)]);
        let unchanged = after(channels_only.clone(), vec![ChannelAction::Day((0, 7200))]);
        assert_eq!(unchanged.request(), channels_only.request());
    }

    #[test]
    fn favourites_group_entry_stays_distinct_from_named_group_and_pages_like_a_group() {
        let named_favourites = LiveGroup::Named("Favourites".into());
        assert_ne!(LiveGroup::Favourites.key(), named_favourites.key());

        let list = after(ChannelList::default(), vec![ChannelAction::Open(LiveGroup::Favourites, None)]);
        assert_eq!(
            list.request(),
            Some(PageRequest { serial: 1, group: LiveGroup::Favourites, search: None, offset: 0, window: None })
        );

        let shelf_page = PlayerFavouritesPageDto {
            items: vec![PlayerFavouriteItemDto {
                kind: PlayerFavouriteKind::Live,
                virtual_id: 42,
                name: "Channel 42".to_string(),
                logo: "/logo.png".to_string(),
                group: "News".to_string(),
                added_at: 100,
            }],
            next_offset: Some(1),
        };
        let list =
            after(list, vec![ChannelAction::Loaded(1, Page::Channels(favourites_page_to_live_page(shelf_page)))]);
        assert_eq!(ids(&list), vec![42]);
        assert_eq!(list.more(), Some(1));

        let list = after(list, vec![ChannelAction::Open(named_favourites.clone(), None)]);
        assert_eq!(
            list.request(),
            Some(PageRequest { serial: 2, group: named_favourites, search: None, offset: 0, window: None })
        );
    }

    #[test]
    fn channel_step_wraps_with_zero_one_and_many_channels() {
        use ChannelStep::{Down, Up};
        assert_eq!(channel_step_index(None, 0, Up), None);
        assert_eq!(channel_step_index(None, 0, Down), None);
        assert_eq!(channel_step_index(Some(0), 0, Down), None);

        assert_eq!(channel_step_index(None, 1, Up), Some(0));
        assert_eq!(channel_step_index(None, 1, Down), Some(0));
        assert_eq!(channel_step_index(Some(0), 1, Up), Some(0));
        assert_eq!(channel_step_index(Some(0), 1, Down), Some(0));

        assert_eq!(channel_step_index(Some(0), 5, Up), Some(4));
        assert_eq!(channel_step_index(Some(4), 5, Down), Some(0));
        assert_eq!(channel_step_index(Some(2), 5, Up), Some(1));
        assert_eq!(channel_step_index(Some(2), 5, Down), Some(3));
        assert_eq!(channel_step_index(None, 5, Up), Some(4));
        assert_eq!(channel_step_index(None, 5, Down), Some(0));
        assert_eq!(channel_step_index(Some(9), 5, Down), Some(0));
    }

    #[test]
    fn channel_stepped_finds_the_neighbour_in_the_loaded_list() {
        use ChannelStep::{Down, Up};
        let items: Vec<Rc<UserLiveChannelDto>> = [10, 20, 30]
            .into_iter()
            .map(|virtual_id| {
                Rc::new(UserLiveChannelDto {
                    virtual_id,
                    name: format!("Channel {virtual_id}"),
                    channel_no: virtual_id,
                    logo: String::new(),
                    group: "News".to_string(),
                    epg_channel_id: None,
                    has_catchup: false,
                    catchup_days: None,
                })
            })
            .collect();
        assert_eq!(channel_stepped(&items, Some(10), Up).map(|c| c.virtual_id), Some(30));
        assert_eq!(channel_stepped(&items, Some(30), Down).map(|c| c.virtual_id), Some(10));
        assert_eq!(channel_stepped(&items, Some(20), Down).map(|c| c.virtual_id), Some(30));
        assert_eq!(channel_stepped(&items, None, Down).map(|c| c.virtual_id), Some(10));
        assert_eq!(channel_stepped(&items, Some(999), Up).map(|c| c.virtual_id), Some(30));
        assert_eq!(channel_stepped(&[], Some(10), Down), None);
    }

    #[test]
    fn favourites_group_entry_visibility_and_initial_selection_follow_count() {
        let groups = vec![UserLiveGroupDto { name: "News".to_string(), channel_count: 5 }];
        assert!(!show_favourites_group(0));
        assert!(show_favourites_group(1));
        assert_eq!(initial_live_group(0, &groups), Some(LiveGroup::Named("News".into())));
        assert_eq!(initial_live_group(2, &groups), Some(LiveGroup::Favourites));
        assert_eq!(initial_live_group(2, &[]), None);
    }

    #[test]
    fn the_all_entry_stays_distinct_from_a_group_named_all() {
        assert_ne!(LiveGroup::All.key(), LiveGroup::Named("All".into()).key());
        assert_ne!(LiveGroup::All.key(), LiveGroup::Named("__all__".into()).key());
        assert_ne!(LiveGroup::All.key(), LiveGroup::Favourites.key());

        let list = after(ChannelList::default(), vec![ChannelAction::Open(LiveGroup::All, None)]);
        assert_eq!(
            list.request(),
            Some(PageRequest { serial: 1, group: LiveGroup::All, search: None, offset: 0, window: None })
        );

        let groups = vec![
            UserLiveGroupDto { name: "All".to_string(), channel_count: 3 },
            UserLiveGroupDto { name: "News".to_string(), channel_count: 4 },
        ];
        assert_eq!(total_live_count(&groups), 7);
        assert_eq!(total_live_count(&[]), 0);
    }

    #[test]
    fn a_new_search_starts_the_list_over_and_drops_late_pages() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open(named("News"), Some((0, 7200))),
                ChannelAction::Loaded(
                    1,
                    Page::Guide(UserLivePageDto {
                        items: vec![UserLiveGuideChannelDto::from_channel(
                            UserLiveChannelDto {
                                virtual_id: 1,
                                name: "Channel 1".to_string(),
                                channel_no: 1,
                                logo: String::new(),
                                group: "News".to_string(),
                                epg_channel_id: None,
                                has_catchup: false,
                                catchup_days: None,
                            },
                            Vec::new(),
                        )],
                        next_offset: Some(1),
                    }),
                ),
            ],
        );
        assert_eq!(ids(&list), vec![1]);

        // The same text again changes nothing.
        let same = after(list.clone(), vec![ChannelAction::Search(None)]);
        assert_eq!(same.request(), list.request());

        // A new text clears the items, keeps group and guide window, and asks from zero.
        let list = after(list, vec![ChannelAction::Search(Some("news".to_string()))]);
        assert_eq!(ids(&list), Vec::<u32>::new());
        assert_eq!(
            list.request(),
            Some(PageRequest {
                serial: 2,
                group: named("News"),
                search: Some("news".to_string()),
                offset: 0,
                window: Some((0, 7200)),
            })
        );

        // The late page of the earlier search is dropped.
        let list = after(list, vec![ChannelAction::Loaded(1, page(1..3, None))]);
        assert_eq!(ids(&list), Vec::<u32>::new());

        // Opening another group and stepping the day keep the text.
        let list = after(list, vec![ChannelAction::Open(named("Sport"), Some((0, 7200)))]);
        assert_eq!(list.request().map(|request| request.search), Some(Some("news".to_string())));
        let list = after(list, vec![ChannelAction::Loaded(3, page(1..2, None)), ChannelAction::Day((10, 20))]);
        assert_eq!(
            list.request(),
            Some(PageRequest {
                serial: 4,
                group: named("Sport"),
                search: Some("news".to_string()),
                offset: 0,
                window: Some((10, 20)),
            })
        );
    }

    #[test]
    fn a_search_over_a_page_keeps_only_matching_names() {
        let names = ["News One", "news Two", "Sport One", "  padded  "];
        let channel = |name: &str| UserLiveChannelDto {
            virtual_id: names.iter().position(|candidate| *candidate == name).unwrap() as u32,
            name: name.to_string(),
            channel_no: 0,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
            catchup_days: None,
        };
        let page = || UserLivePageDto { items: names.iter().map(|name| channel(name)).collect(), next_offset: Some(4) };

        let found = search_in_page(page(), Some("NEWS"));
        assert_eq!(found.items.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), vec!["News One", "news Two"]);
        assert_eq!(found.next_offset, Some(4), "paging offsets stay the server offsets");

        assert_eq!(search_in_page(page(), Some("  ")).items.len(), 4);
        assert_eq!(search_in_page(page(), None).items.len(), 4);
        assert_eq!(search_in_page(page(), Some("padded")).items.len(), 1);
    }
}
