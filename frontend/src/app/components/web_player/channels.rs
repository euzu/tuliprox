use shared::model::{UserLiveChannelDto, UserLivePageDto};
use std::rc::Rc;
use yew::Reducible;

/// The channels of the open group, as far as they are loaded. At most one page is on its way.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ChannelList {
    pub group: Option<Rc<str>>,
    pub items: Vec<Rc<UserLiveChannelDto>>,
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
}

pub(super) enum ChannelAction {
    Open(Rc<str>),
    /// The end of the list is in view.
    More,
    /// Asks again after a failure.
    Retry,
    Loaded(u32, UserLivePageDto<UserLiveChannelDto>),
    Failed(u32),
}

impl ChannelList {
    pub fn request(&self) -> Option<PageRequest> {
        let (group, offset) = self.group.clone().zip(self.loading)?;
        Some(PageRequest { serial: self.serial, group, offset })
    }

    pub const fn is_loading(&self) -> bool { self.loading.is_some() }

    /// Offset of the next page while it can be asked for.
    pub fn more(&self) -> Option<usize> { self.next_offset.filter(|_| self.loading.is_none() && !self.failed) }
}

impl Reducible for ChannelList {
    type Action = ChannelAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        match action {
            ChannelAction::Open(group) => {
                if self.group.as_ref() == Some(&group) {
                    return self;
                }
                let serial = self.serial.wrapping_add(1);
                Rc::new(Self { group: Some(group), loading: Some(0), serial, ..Self::default() })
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
                list.items.extend(page.items.into_iter().map(Rc::new));
                list.next_offset = page.next_offset;
                list.loading = None;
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

    fn page(ids: std::ops::Range<u32>, next_offset: Option<usize>) -> UserLivePageDto<UserLiveChannelDto> {
        let channel = |virtual_id: u32| UserLiveChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup: false,
        };
        UserLivePageDto { items: ids.map(channel).collect(), next_offset }
    }

    fn after(list: ChannelList, actions: Vec<ChannelAction>) -> ChannelList {
        (*actions.into_iter().fold(Rc::new(list), Reducible::reduce)).clone()
    }

    fn ids(list: &ChannelList) -> Vec<u32> { list.items.iter().map(|channel| channel.virtual_id).collect() }

    #[test]
    fn pages_follow_each_other_one_at_a_time() {
        let list = after(ChannelList::default(), vec![ChannelAction::Open("News".into()), ChannelAction::More]);
        assert_eq!(list.request(), Some(PageRequest { serial: 1, group: "News".into(), offset: 0 }));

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
                ChannelAction::Open("News".into()),
                ChannelAction::Open("Sport".into()),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Failed(1),
            ],
        );
        assert_eq!((ids(&list), list.failed), (vec![], false));
        assert_eq!(list.request(), Some(PageRequest { serial: 2, group: "Sport".into(), offset: 0 }));
    }

    #[test]
    fn a_failed_page_is_asked_for_again_only_on_request() {
        let list = after(
            ChannelList::default(),
            vec![
                ChannelAction::Open("News".into()),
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
                ChannelAction::Open("News".into()),
                ChannelAction::Loaded(1, page(1..3, None)),
                ChannelAction::Open("News".into()),
            ],
        );
        assert_eq!((ids(&list), list.request()), (vec![1, 2], None));
    }
}
