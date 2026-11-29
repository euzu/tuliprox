//! EPG record conversions: `shared::model::EpgProgramme` /
//! `PluginEpgChannel` <-> the WIT `epg-types` records .
//!
//! The channel id of an `EpgProgramme` is transient host-side (`#[serde(skip)]`,
//! private). It goes to the guest as `epg-programme.channel` and is
//! **re-attached on return** from the host's own id: the guest's spelling is
//! only looked up, ASCII case-insensitively, so a plugin that upper-cases an id
//! cannot detach a programme from its channel, and one that names an unknown
//! channel loses the programme. `extra` is host -> guest only in ABI 1.0 and the
//! host has nothing to put in it for a programme, so it is always sent empty and
//! ignored on return.

use shared::{
    model::{EpgCategory, EpgEpisodeNum, EpgProgramme, PluginEpgChannel},
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::utils::with_folded_epg_id;
use tuliprox_plugin_api::bindings::tuliprox::plugin::{
    epg_types::{EpgCategory as WitCategory, EpgChannel as WitChannel, EpgProgramme as WitProgramme},
    epg_types_v1_1::{EpgEpisodeNum as WitEpisodeNum, EpgProgrammeV11 as WitProgrammeV11},
};

pub(crate) fn channel_to_wit(channel: &PluginEpgChannel) -> WitChannel {
    WitChannel { id: channel.id.clone(), names: channel.names.clone(), icon: channel.icon.clone() }
}

#[cfg(test)]
pub(crate) fn channel_from_wit(channel: WitChannel) -> PluginEpgChannel {
    PluginEpgChannel { id: channel.id, names: channel.names, icon: channel.icon }
}

struct CommonProgrammeFields {
    channel: String,
    start: i64,
    stop: i64,
    title: Option<String>,
    description: Option<String>,
    categories: Vec<WitCategory>,
    catchup_id: Option<String>,
    icon: Option<String>,
    is_live: bool,
    is_new: bool,
    previously_shown: bool,
    extra: Vec<(String, String)>,
}

fn common_programme_to_wit(programme: &EpgProgramme) -> CommonProgrammeFields {
    CommonProgrammeFields {
        channel: programme.get_transient_channel_id().to_string(),
        start: programme.start,
        stop: programme.stop,
        title: programme.title.as_ref().map(ToString::to_string),
        description: programme.desc.as_ref().map(ToString::to_string),
        categories: programme
            .categories
            .iter()
            .map(|category| WitCategory {
                value: category.value.to_string(),
                lang: category.lang.as_ref().map(ToString::to_string),
            })
            .collect(),
        catchup_id: programme.catchup_id.as_ref().map(ToString::to_string),
        icon: programme.icon.as_ref().map(ToString::to_string),
        is_live: programme.is_live,
        is_new: programme.is_new,
        previously_shown: programme.previously_shown,
        extra: Vec::new(),
    }
}

/// The guest-facing 1.0 view of `programme`.
pub(crate) fn programme_to_wit(programme: &EpgProgramme) -> WitProgramme {
    let common = common_programme_to_wit(programme);
    WitProgramme {
        channel: common.channel,
        start: common.start,
        stop: common.stop,
        title: common.title,
        description: common.description,
        categories: common.categories,
        catchup_id: common.catchup_id,
        icon: common.icon,
        is_live: common.is_live,
        is_new: common.is_new,
        previously_shown: common.previously_shown,
        extra: common.extra,
    }
}

/// The guest-facing v1-1 view of `programme`, carrying `sub_title` and `episode_nums`.
pub(crate) fn programme_to_wit_v1_1(programme: &EpgProgramme) -> WitProgrammeV11 {
    let common = common_programme_to_wit(programme);
    WitProgrammeV11 {
        channel: common.channel,
        start: common.start,
        stop: common.stop,
        title: common.title,
        description: common.description,
        categories: common.categories,
        catchup_id: common.catchup_id,
        icon: common.icon,
        is_live: common.is_live,
        is_new: common.is_new,
        previously_shown: common.previously_shown,
        extra: common.extra,
        sub_title: programme.sub_title.as_ref().map(ToString::to_string),
        episode_nums: programme
            .episode_nums
            .iter()
            .map(|episode_num| WitEpisodeNum {
                system: episode_num.system.as_ref().map(ToString::to_string),
                value: episode_num.value.to_string(),
            })
            .collect(),
    }
}

/// The channel ids a call carried, to re-attach on return.
///
/// A returned programme names its channel in any ASCII case and gets the host's
/// spelling back. An empty channel is accepted when the call carried exactly one
/// channel (`enrich-programmes`), because there is nothing to disambiguate.
#[derive(Debug, Default)]
pub(crate) struct ChannelIds {
    by_folded: HashMap<String, Arc<str>>,
}

impl ChannelIds {
    /// The distinct channels of `programmes`, first spelling wins.
    pub(crate) fn of(programmes: &[EpgProgramme]) -> Self {
        let mut ids = Self::default();
        for programme in programmes {
            ids.add(programme.get_transient_channel_id());
        }
        ids
    }

    pub(crate) fn single(id: &Arc<str>) -> Self {
        let mut ids = Self::default();
        ids.add(id);
        ids
    }

    fn add(&mut self, id: &Arc<str>) {
        with_folded_epg_id(id, |folded| {
            if !self.by_folded.contains_key(folded) {
                self.by_folded.insert(folded.to_string(), Arc::clone(id));
            }
        });
    }

    fn resolve(&self, id: &str) -> Option<&Arc<str>> {
        if id.is_empty() && self.by_folded.len() == 1 {
            return self.by_folded.values().next();
        }
        with_folded_epg_id(id, |folded| self.by_folded.get(folded))
    }
}

fn common_programme_from_wit(fields: CommonProgrammeFields, ids: &ChannelIds) -> Option<EpgProgramme> {
    let channel = Arc::clone(ids.resolve(&fields.channel)?);
    let mut programme = EpgProgramme::new_all(
        fields.start,
        fields.stop,
        channel,
        fields.title.map(Internable::intern),
        fields.description.map(Internable::intern),
        fields.catchup_id.map(Internable::intern),
    );
    programme.categories = fields
        .categories
        .into_iter()
        .map(|category| EpgCategory { value: category.value.intern(), lang: category.lang.map(Internable::intern) })
        .collect();
    programme.icon = fields.icon.map(Internable::intern);
    programme.is_live = fields.is_live;
    programme.is_new = fields.is_new;
    programme.previously_shown = fields.previously_shown;
    Some(programme)
}

/// The host programme for 1.0 `wit`, or `None` when its channel is not one of `ids`.
pub(crate) fn programme_from_wit(wit: WitProgramme, ids: &ChannelIds) -> Option<EpgProgramme> {
    common_programme_from_wit(
        CommonProgrammeFields {
            channel: wit.channel,
            start: wit.start,
            stop: wit.stop,
            title: wit.title,
            description: wit.description,
            categories: wit.categories,
            catchup_id: wit.catchup_id,
            icon: wit.icon,
            is_live: wit.is_live,
            is_new: wit.is_new,
            previously_shown: wit.previously_shown,
            extra: wit.extra,
        },
        ids,
    )
}

/// The host programme for v1-1 `wit`, or `None` when its channel is not one of `ids`.
pub(crate) fn programme_from_wit_v1_1(wit: WitProgrammeV11, ids: &ChannelIds) -> Option<EpgProgramme> {
    let mut programme = common_programme_from_wit(
        CommonProgrammeFields {
            channel: wit.channel,
            start: wit.start,
            stop: wit.stop,
            title: wit.title,
            description: wit.description,
            categories: wit.categories,
            catchup_id: wit.catchup_id,
            icon: wit.icon,
            is_live: wit.is_live,
            is_new: wit.is_new,
            previously_shown: wit.previously_shown,
            extra: wit.extra,
        },
        ids,
    )?;
    programme.sub_title = wit.sub_title.map(Internable::intern);
    programme.episode_nums = wit
        .episode_nums
        .into_iter()
        .map(|episode_num| EpgEpisodeNum {
            system: episode_num.system.map(Internable::intern),
            value: episode_num.value.intern(),
        })
        .collect();
    Some(programme)
}

/// Copy the host-only fields (`sub_title`, `episode_nums`) that the guest ABI
/// cannot carry from the programmes `sent` in a call into the programmes the
/// guest `returned`.
///
/// A returned programme takes the fields of the sent programme with the same
/// channel, start and stop. When that slot held several sent programmes, the
/// unused ones whose `title` and `catchup_id` equal the returned programme's
/// are the candidates; they apply only when they all carry the same fields, so
/// a guest that drops, reorders or rewrites one of them never gets the fields
/// of another. A returned programme without a match keeps the empty defaults.
/// The guest was shown `sent_channel` for every sent programme when it is
/// given (`enrich-programmes` names the channel per call); otherwise each
/// programme's own id is the channel of the call.
pub(crate) fn restore_host_fields(sent: &[EpgProgramme], sent_channel: Option<&str>, returned: &mut [EpgProgramme]) {
    let sent_channel_folded = sent_channel.map(|channel| with_folded_epg_id(channel, str::to_owned));
    let mut by_key: HashMap<(String, i64, i64), Vec<usize>> = HashMap::new();
    for (index, programme) in sent.iter().enumerate() {
        let channel = match &sent_channel_folded {
            Some(folded) => folded.clone(),
            None => with_folded_epg_id(programme.get_transient_channel_id(), str::to_owned),
        };
        by_key.entry((channel, programme.start, programme.stop)).or_default().push(index);
    }
    let mut used = vec![false; sent.len()];
    for programme in returned {
        let channel = with_folded_epg_id(programme.get_transient_channel_id(), str::to_owned);
        let Some(indices) = by_key.get(&(channel, programme.start, programme.stop)) else { continue };
        let Some(index) = restore_source(sent, indices, &used, programme) else { continue };
        used[index] = true;
        let source = &sent[index];
        programme.sub_title.clone_from(&source.sub_title);
        programme.episode_nums.clone_from(&source.episode_nums);
    }
}

/// The sent programme whose host fields `returned` takes, or `None` when the
/// slot's candidates are ambiguous (see [`restore_host_fields`]).
fn restore_source(sent: &[EpgProgramme], indices: &[usize], used: &[bool], returned: &EpgProgramme) -> Option<usize> {
    if let [index] = indices {
        return (!used[*index]).then_some(*index);
    }
    let mut candidates = indices.iter().copied().filter(|&index| {
        let source = &sent[index];
        !used[index] && source.title == returned.title && source.catchup_id == returned.catchup_id
    });
    let first = candidates.next()?;
    let same_fields = |index: usize| {
        sent[index].sub_title == sent[first].sub_title && sent[index].episode_nums == sent[first].episode_nums
    };
    candidates.all(same_fields).then_some(first)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LoadedMerge {
    /// Channels whose names or icon changed.
    pub(crate) modified: usize,
    /// Returned ids that match no channel, and repeats of one that did.
    pub(crate) ignored: usize,
}

/// Apply a sparse `on-epg-loaded` result: a returned id (ASCII case-insensitive)
/// replaces that channel's names and icon, nothing else. The channel keeps its
/// own id spelling; channels not returned are untouched; the first entry for an
/// id wins.
pub(crate) fn merge_loaded(channels: &mut [PluginEpgChannel], returned: Vec<WitChannel>) -> LoadedMerge {
    let index: HashMap<String, usize> = channels
        .iter()
        .enumerate()
        .rev()
        .map(|(position, channel)| (with_folded_epg_id(&channel.id, str::to_string), position))
        .collect();
    let mut merge = LoadedMerge::default();
    let mut answered = vec![false; channels.len()];
    for answer in returned {
        let Some(&position) = with_folded_epg_id(&answer.id, |folded| index.get(folded)) else {
            merge.ignored += 1;
            continue;
        };
        if std::mem::replace(&mut answered[position], true) {
            merge.ignored += 1;
            continue;
        }
        let channel = &mut channels[position];
        if channel.names != answer.names || channel.icon != answer.icon {
            channel.names = answer.names;
            channel.icon = answer.icon;
            merge.modified += 1;
        }
    }
    merge
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(channel: &str, start: i64) -> EpgProgramme {
        EpgProgramme::new_all(
            start,
            start + 3600,
            channel.intern(),
            Some("Title".intern()),
            Some("Description".intern()),
            Some("catchup-1".intern()),
        )
    }

    fn rich_programme() -> EpgProgramme {
        let mut programme = programme("BBC.One", 1_700_000_000);
        programme.categories = vec![
            EpgCategory { value: "News".intern(), lang: Some("en".intern()) },
            EpgCategory { value: "Sport".intern(), lang: None },
        ];
        programme.icon = Some("http://img/p.png".intern());
        programme.is_live = true;
        programme.is_new = true;
        programme.previously_shown = true;
        programme
    }

    fn episode_num(system: Option<&str>, value: &str) -> EpgEpisodeNum {
        EpgEpisodeNum { system: system.map(Internable::intern), value: value.intern() }
    }

    /// A sent programme with the host-only fields the guest ABI cannot carry.
    fn episode_programme(channel: &str, start: i64, value: &str) -> EpgProgramme {
        let mut programme = programme(channel, start);
        programme.sub_title = Some(value.intern());
        programme.episode_nums = vec![episode_num(Some("xmltv_ns"), value)];
        programme
    }

    /// A programme as a guest returns it, without the host-only fields.
    fn returned_programme(channel: &str, start: i64, stop: i64) -> EpgProgramme {
        EpgProgramme::new(start, stop, channel.intern())
    }

    #[test]
    fn a_matching_returned_programme_takes_the_host_fields() {
        let sent = vec![episode_programme("ch", 600, "0.1.0/1")];
        let mut returned = vec![returned_programme("ch", 600, 4_200)];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, Some("0.1.0/1".intern()));
        assert_eq!(returned[0].episode_nums, vec![episode_num(Some("xmltv_ns"), "0.1.0/1")]);
    }

    #[test]
    fn a_returned_programme_without_a_match_keeps_the_empty_defaults() {
        let sent = vec![episode_programme("ch", 600, "0.1.0/1")];
        let mut returned = vec![returned_programme("ch", 600, 4_200), returned_programme("other", 600, 4_200)];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[1].sub_title, None);
        assert_eq!(returned[1].episode_nums.len(), 0);
    }

    /// A sent programme in a shared slot, told apart by its title.
    fn titled_programme(start: i64, title: &str) -> EpgProgramme {
        let mut programme = episode_programme("ch", start, title);
        programme.title = Some(title.intern());
        programme
    }

    fn returned_titled(start: i64, title: &str) -> EpgProgramme {
        let mut programme = returned_programme("ch", start, start + 3600);
        programme.title = Some(title.intern());
        programme.catchup_id = Some("catchup-1".intern());
        programme
    }

    #[test]
    fn a_shared_slot_is_matched_by_title_and_catchup_id() {
        let sent = vec![titled_programme(600, "first"), titled_programme(600, "second")];
        // The guest dropped `first` and kept `second`.
        let mut returned = vec![returned_titled(600, "second")];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, Some("second".intern()));
        assert_eq!(returned[0].episode_nums, vec![episode_num(Some("xmltv_ns"), "second")]);
    }

    #[test]
    fn a_shared_slot_with_ambiguous_candidates_takes_no_fields() {
        // Same title and catchup id, different host fields.
        let sent = vec![episode_programme("ch", 600, "first"), episode_programme("ch", 600, "second")];
        let mut returned = vec![returned_titled(600, "Title")];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, None);
        assert_eq!(returned[0].episode_nums.len(), 0);
        // A rewritten title in a shared slot matches no candidate.
        let sent = vec![titled_programme(600, "first"), titled_programme(600, "second")];
        let mut returned = vec![returned_titled(600, "renamed")];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, None);
    }

    #[test]
    fn identical_candidates_in_a_shared_slot_are_used_once_each() {
        let sent = vec![episode_programme("ch", 600, "same"), episode_programme("ch", 600, "same")];
        let mut returned =
            vec![returned_titled(600, "Title"), returned_titled(600, "Title"), returned_titled(600, "Title")];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, Some("same".intern()));
        assert_eq!(returned[1].sub_title, Some("same".intern()));
        assert_eq!(returned[2].sub_title, None);
    }

    #[test]
    fn a_unique_slot_keeps_its_fields_when_the_guest_rewrites_the_title() {
        let sent = vec![titled_programme(600, "first")];
        let mut returned = vec![returned_titled(600, "renamed"), returned_titled(600, "renamed")];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, Some("first".intern()));
        assert_eq!(returned[1].sub_title, None);
    }

    #[test]
    fn a_returned_programme_with_a_changed_start_takes_no_fields() {
        let sent = vec![episode_programme("ch", 600, "0.1.0/1")];
        let mut returned = vec![returned_programme("ch", 601, 4_201)];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, None);
        assert_eq!(returned[0].episode_nums.len(), 0);
    }

    #[test]
    fn the_channel_of_the_call_matches_a_sent_programme_that_carries_none() {
        let sent = vec![episode_programme("", 600, "0.1.0/1")];
        let mut returned = vec![returned_programme("ch", 600, 4_200)];
        restore_host_fields(&sent, Some("ch"), &mut returned);
        assert_eq!(returned[0].sub_title, Some("0.1.0/1".intern()));
        assert_eq!(returned[0].episode_nums, vec![episode_num(Some("xmltv_ns"), "0.1.0/1")]);
    }

    #[test]
    fn restore_host_fields_matches_channel_case_insensitively() {
        let sent = vec![episode_programme("Mixed.Case", 600, "first"), episode_programme("mixed.case", 700, "second")];
        let mut returned =
            vec![returned_programme("Mixed.Case", 600, 4_200), returned_programme("Mixed.Case", 700, 4_300)];
        restore_host_fields(&sent, None, &mut returned);
        assert_eq!(returned[0].sub_title, Some("first".intern()));
        assert_eq!(returned[0].episode_nums, vec![episode_num(Some("xmltv_ns"), "first")]);
        assert_eq!(returned[1].sub_title, Some("second".intern()));
        assert_eq!(returned[1].episode_nums, vec![episode_num(Some("xmltv_ns"), "second")]);
    }

    fn assert_same(left: &EpgProgramme, right: &EpgProgramme) {
        assert_eq!(left.get_transient_channel_id(), right.get_transient_channel_id());
        assert_eq!((left.start, left.stop), (right.start, right.stop));
        assert_eq!(left.title, right.title);
        assert_eq!(left.desc, right.desc);
        assert_eq!(left.catchup_id, right.catchup_id);
        assert_eq!(left.categories, right.categories);
        assert_eq!(left.icon, right.icon);
        assert_eq!(
            (left.is_live, left.is_new, left.previously_shown),
            (right.is_live, right.is_new, right.previously_shown)
        );
    }

    #[test]
    fn programmes_round_trip_field_for_field() {
        let cases = [
            ("bare", EpgProgramme::new(10, 20, "ch".intern())),
            ("titled", programme("ch", 100)),
            ("rich", rich_programme()),
            ("negative times", EpgProgramme::new(-5, -1, "ch".intern())),
        ];
        for (name, original) in cases {
            let ids = ChannelIds::of(std::slice::from_ref(&original));
            let back =
                programme_from_wit(programme_to_wit(&original), &ids).unwrap_or_else(|| panic!("{name}: dropped"));
            assert_same(&original, &back);
        }
    }

    #[test]
    fn wit_programme_carries_every_field_and_an_empty_extra() {
        let wit = programme_to_wit(&rich_programme());
        assert_eq!(wit.channel, "BBC.One");
        assert_eq!((wit.start, wit.stop), (1_700_000_000, 1_700_003_600));
        assert_eq!(wit.title.as_deref(), Some("Title"));
        assert_eq!(wit.description.as_deref(), Some("Description"));
        assert_eq!(wit.catchup_id.as_deref(), Some("catchup-1"));
        assert_eq!(wit.icon.as_deref(), Some("http://img/p.png"));
        assert_eq!(wit.categories.len(), 2);
        assert_eq!(wit.categories[0].lang.as_deref(), Some("en"));
        assert_eq!(wit.categories[1].lang, None);
        assert!(wit.is_live && wit.is_new && wit.previously_shown);
        assert_eq!(wit.extra.len(), 0);
    }

    fn rich_programme_v1_1() -> EpgProgramme {
        let mut programme = rich_programme();
        programme.sub_title = Some("Pilot".intern());
        programme.episode_nums = vec![episode_num(Some("xmltv_ns"), "0.0.0/1"), episode_num(None, "S01E01")];
        programme
    }

    #[test]
    fn programmes_v1_1_round_trip_field_for_field() {
        let cases = [
            ("bare", EpgProgramme::new(10, 20, "ch".intern())),
            ("titled", programme("ch", 100)),
            ("rich_v1_1", rich_programme_v1_1()),
            ("negative times", EpgProgramme::new(-5, -1, "ch".intern())),
        ];
        for (name, original) in cases {
            let ids = ChannelIds::of(std::slice::from_ref(&original));
            let back = programme_from_wit_v1_1(programme_to_wit_v1_1(&original), &ids)
                .unwrap_or_else(|| panic!("{name}: dropped"));
            assert_same(&original, &back);
            assert_eq!(original.sub_title, back.sub_title, "{name}: sub_title");
            assert_eq!(original.episode_nums, back.episode_nums, "{name}: episode_nums");
        }
    }

    #[test]
    fn wit_programme_v1_1_carries_every_field_and_an_empty_extra() {
        let wit = programme_to_wit_v1_1(&rich_programme_v1_1());
        assert_eq!(wit.channel, "BBC.One");
        assert_eq!((wit.start, wit.stop), (1_700_000_000, 1_700_003_600));
        assert_eq!(wit.title.as_deref(), Some("Title"));
        assert_eq!(wit.description.as_deref(), Some("Description"));
        assert_eq!(wit.catchup_id.as_deref(), Some("catchup-1"));
        assert_eq!(wit.icon.as_deref(), Some("http://img/p.png"));
        assert_eq!(wit.categories.len(), 2);
        assert_eq!(wit.categories[0].lang.as_deref(), Some("en"));
        assert_eq!(wit.categories[1].lang, None);
        assert!(wit.is_live && wit.is_new && wit.previously_shown);
        assert_eq!(wit.extra.len(), 0);
        assert_eq!(wit.sub_title.as_deref(), Some("Pilot"));
        assert_eq!(wit.episode_nums.len(), 2);
        assert_eq!(wit.episode_nums[0].system.as_deref(), Some("xmltv_ns"));
        assert_eq!(wit.episode_nums[0].value, "0.0.0/1");
        assert_eq!(wit.episode_nums[1].system, None);
        assert_eq!(wit.episode_nums[1].value, "S01E01");
    }

    #[test]
    fn v1_1_unknown_channel_is_dropped_and_host_spelling_wins() {
        let original = rich_programme_v1_1();
        let ids = ChannelIds::of(std::slice::from_ref(&original));

        let mut folded = programme_to_wit_v1_1(&original);
        folded.channel = "bbc.one".to_string();
        let back = programme_from_wit_v1_1(folded, &ids).expect("case-insensitive channel");
        assert_eq!(back.get_transient_channel_id().as_ref(), "BBC.One");
        assert_eq!(back.sub_title, original.sub_title);
        assert_eq!(back.episode_nums, original.episode_nums);

        let mut unknown = programme_to_wit_v1_1(&original);
        unknown.channel = "bbc.two".to_string();
        assert!(programme_from_wit_v1_1(unknown, &ids).is_none());
    }

    #[test]
    fn the_returned_channel_is_matched_case_insensitively_and_the_host_spelling_wins() {
        let original = programme("BBC.One", 0);
        let ids = ChannelIds::of(std::slice::from_ref(&original));
        let cases = [
            ("same", "BBC.One", Some("BBC.One")),
            ("lowered", "bbc.one", Some("BBC.One")),
            ("shouted", "BBC.ONE", Some("BBC.One")),
            ("unknown", "bbc.two", None),
            ("empty with several channels would be ambiguous, one channel is fine", "", Some("BBC.One")),
        ];
        for (name, guest_channel, expected) in cases {
            let mut wit = programme_to_wit(&original);
            wit.channel = guest_channel.to_string();
            let back = programme_from_wit(wit, &ids);
            assert_eq!(back.as_ref().map(|p| p.get_transient_channel_id().as_ref()), expected, "{name}");
        }
    }

    #[test]
    fn an_empty_channel_is_refused_when_the_call_carried_several() {
        let programmes = [programme("a", 0), programme("b", 0)];
        let ids = ChannelIds::of(&programmes);
        let mut wit = programme_to_wit(&programmes[0]);
        wit.channel = String::new();
        assert!(programme_from_wit(wit, &ids).is_none());
    }

    #[test]
    fn channel_ids_keep_the_first_spelling() {
        let programmes = [programme("Mixed.Case", 0), programme("mixed.case", 60)];
        let ids = ChannelIds::of(&programmes);
        let mut wit = programme_to_wit(&programmes[1]);
        wit.channel = "MIXED.CASE".to_string();
        let back = programme_from_wit(wit, &ids).expect("known channel");
        assert_eq!(back.get_transient_channel_id().as_ref(), "Mixed.Case");
    }

    #[test]
    fn epg_channels_round_trip() {
        let cases = [
            PluginEpgChannel::default(),
            PluginEpgChannel { id: "bbc.one".into(), names: vec!["BBC One".into()], icon: None },
            PluginEpgChannel {
                id: "Mixed.Id".into(),
                names: vec!["First".into(), "Second".into()],
                icon: Some("http://img/c.png".into()),
            },
        ];
        for original in cases {
            assert_eq!(channel_from_wit(channel_to_wit(&original)), original);
        }
    }

    fn channel(id: &str, names: &[&str], icon: Option<&str>) -> PluginEpgChannel {
        PluginEpgChannel {
            id: id.to_string(),
            names: names.iter().map(ToString::to_string).collect(),
            icon: icon.map(ToString::to_string),
        }
    }

    #[test]
    fn a_loaded_result_is_sparse_and_replaces_names_and_icon_only() {
        let mut channels = vec![
            channel("A.one", &["Alpha"], None),
            channel("b.two", &["Beta"], Some("old.png")),
            channel("c.three", &["Gamma"], None),
        ];
        let returned = vec![
            // case-insensitive hit: the host keeps its own spelling of the id
            WitChannel { id: "a.ONE".into(), names: vec!["Alpha HD".into(), "Alpha".into()], icon: None },
            // identical answer is not a modification
            WitChannel { id: "c.three".into(), names: vec!["Gamma".into()], icon: None },
            // unknown id
            WitChannel { id: "nope".into(), names: vec!["x".into()], icon: None },
            // a repeat of an answered id
            WitChannel { id: "A.one".into(), names: vec!["later".into()], icon: None },
        ];
        let merge = merge_loaded(&mut channels, returned);
        assert_eq!(merge, LoadedMerge { modified: 1, ignored: 2 });
        assert_eq!(channels[0], channel("A.one", &["Alpha HD", "Alpha"], None));
        assert_eq!(channels[1], channel("b.two", &["Beta"], Some("old.png")));
        assert_eq!(channels[2], channel("c.three", &["Gamma"], None));
    }

    #[test]
    fn a_loaded_result_may_clear_the_icon() {
        let mut channels = vec![channel("a", &["A"], Some("old.png"))];
        let merge =
            merge_loaded(&mut channels, vec![WitChannel { id: "a".into(), names: vec!["A".into()], icon: None }]);
        assert_eq!(merge.modified, 1);
        assert_eq!(channels[0].icon, None);
    }
}
