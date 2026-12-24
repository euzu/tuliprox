use crate::app::components::playlist::{local_offset_secs, EpgGridModel, ModelRef};
use shared::model::{UserLiveChannelDto, UserLiveGuideChannelDto, UserLivePageDto};
use std::rc::Rc;
use yew::Reducible;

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
    pub group: Option<Rc<str>>,
    pub items: Vec<Rc<UserLiveChannelDto>>,
    /// Set while the group is open with its programmes.
    pub guide: Option<Guide>,
    next_offset: Option<usize>,
    /// Offset of the page on its way.
    loading: Option<usize>,
    pub failed: bool,
    /// Grows with every opened group, so the late page of another group is recognized.
    serial: u32,
}

/// A page the view has to ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PageRequest {
    pub serial: u32,
    pub group: Rc<str>,
    pub offset: usize,
    pub window: Option<GuideWindow>,
}

pub(super) enum Page {
    Channels(UserLivePageDto<UserLiveChannelDto>),
    Guide(UserLivePageDto<UserLiveGuideChannelDto>),
}

pub(super) enum ChannelAction {
    /// Opens a group, with programmes when there is a window for them.
    Open(Rc<str>, Option<GuideWindow>),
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
    }
}

impl ChannelList {
    pub fn request(&self) -> Option<PageRequest> {
        let (group, offset) = self.group.clone().zip(self.loading)?;
        let window = self.guide.as_ref().map(|guide| (guide.model.0.start, guide.model.0.stop));
        Some(PageRequest { serial: self.serial, group, offset, window })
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
                let (serial, guide) = (self.serial.wrapping_add(1), window.map(Guide::new));
                Rc::new(Self { group: Some(group), guide, loading: Some(0), serial, ..Self::default() })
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

    fn page(ids: std::ops::Range<u32>, next_offset: Option<usize>) -> Page {
        let channel = |virtual_id: u32| UserLiveChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
        };
        Page::Channels(UserLivePageDto { items: ids.map(channel).collect(), next_offset })
    }

    fn after(list: ChannelList, actions: Vec<ChannelAction>) -> ChannelList {
        (*actions.into_iter().fold(Rc::new(list), Reducible::reduce)).clone()
    }

    fn ids(list: &ChannelList) -> Vec<u32> { list.items.iter().map(|channel| channel.virtual_id).collect() }

    #[test]
    fn pages_follow_each_other_one_at_a_time() {
        let list = after(ChannelList::default(), vec![ChannelAction::Open("News".into(), None), ChannelAction::More]);
        assert_eq!(list.request(), Some(PageRequest { serial: 1, group: "News".into(), offset: 0, window: None }));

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
                ChannelAction::Open("News".into(), None),
                ChannelAction::Open("Sport".into(), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Failed(1),
            ],
        );
        assert_eq!((ids(&list), list.failed), (vec![], false));
        assert_eq!(list.request(), Some(PageRequest { serial: 2, group: "Sport".into(), offset: 0, window: None }));
    }

    #[test]
    fn a_failed_page_is_asked_for_again_only_on_request() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open("News".into(), None),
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
                ChannelAction::Open("News".into(), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Open("News".into(), None),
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
                ChannelAction::Open("News".into(), None),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Open("News".into(), Some((0, 7200))),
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
}
