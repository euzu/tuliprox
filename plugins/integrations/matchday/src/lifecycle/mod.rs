//! Channel lifecycle policy: which event channels a run wants, what each one
//! is, and which channels must go.
//!
//! The host hands in the run's matched streams, the events they matched, the
//! previous channel state and the numbers other channels occupy. The planner
//! answers with a complete desired list — stable channel ids, the template
//! selection and the inputs a later render step needs, channel numbers, and
//! the ordered streams of each channel — plus the streams and channels it
//! dropped and why. Nothing here touches the network or a clock: `now_unix`
//! is a parameter.
//!
//! Per stream the policy applies, in order:
//!
//! 1. the event must be known;
//! 2. an exception keyword may override the duplicate mode or drop the stream;
//! 3. the event template decides the custom duration and whether the channel
//!    can exist at all;
//! 4. the create/delete timing decides whether the event is inside its window;
//! 5. the duplicate mode decides whether streams share a channel, each get
//!    one, or the first wins;
//! 6. feed separation puts the home and away feeds on their own channels.
//!
//! Afterwards members are ordered by the stream-ordering rules, the stream a
//! viewer is watching is pinned while the event airs, an event in progress
//! keeps its last known streams, and the survivors are numbered lane by lane.

pub mod assignment;
pub mod consolidation;
pub mod groups;
pub mod identity;
pub mod ordering;
pub mod timing;

use crate::{
    matching::result::ExcludedReason,
    model::{Event, SeasonType},
    numbering::{
        assign_numbers, should_run_reset, ChannelKind, LaneResolver, NumberingChannel, NumberingOutcome,
        NumberingSettings, PreviousNumber,
    },
};
pub use assignment::{AssignmentScope, EventTemplate, TemplateAssignment, TemplateSelection};
pub use consolidation::{
    keyword_display_value, ChannelIdentity, DuplicateMode, ExceptionKeyword, FeedLabelStyle, FeedSeparationSettings,
    KeywordMatch, KeywordSet, UnlabeledStreams,
};
pub use groups::{GroupContext, GroupSettings};
pub use identity::{effective_event_id, event_identity_text, event_tvg_id, FeedSide, EVENT_TVG_PREFIX};
use ordering::{OrderingEngine, NO_MATCH_PRIORITY};
pub use ordering::{OrderingSettings, StreamFacts, StreamMatchType};
use std::collections::{BTreeMap, BTreeSet};
pub use timing::{CreateTiming, DeleteTiming, TimingSettings};

/// One matched stream, as the matching layer hands it to the lifecycle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatchedStream {
    /// The stream's stable key in its source.
    pub stream_key: String,
    /// The M3U account (input) name.
    pub input_name: String,
    /// The source group name.
    pub group: String,
    /// The stream name.
    pub stream_name: String,
    /// The stream URL.
    pub url: String,
    /// The event the stream matched.
    pub event_id: String,
    /// The card/session segment (`prelims`, `sprint`).
    pub segment: Option<String>,
    /// Which side the feed belongs to, when known.
    pub feed_side: Option<FeedSide>,
    /// The feed's provider team id, for feed-separated channels.
    pub feed_team_id: Option<String>,
    /// The exception keyword the match recorded, if any.
    pub keyword: Option<String>,
    pub match_type: StreamMatchType,
    /// How the stream matched (`epg`, `fuzzy`, ...).
    pub match_method: Option<String>,
    /// The matched EPG programme's title, for keyword evidence.
    pub program_title: Option<String>,
    /// Whether the game lists a local broadcast; `None` when unknown.
    pub local_broadcast: Option<bool>,
}

impl MatchedStream {
    /// A stream naming one event.
    #[must_use]
    pub fn new(stream_key: &str, stream_name: &str, event_id: &str) -> Self {
        Self {
            stream_key: stream_key.to_string(),
            stream_name: stream_name.to_string(),
            event_id: event_id.to_string(),
            ..MatchedStream::default()
        }
    }
}

/// A stream the previous run held, with the input that carried it.
///
/// A stream key is unique only within its input, so the pair is the member's
/// identity: the same key in another input is a different stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviousMember {
    pub input: String,
    pub stream_key: String,
}

/// A channel the previous run created.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviousChannel {
    /// The stable id (tvg id).
    pub id: String,
    /// The event id with its segment.
    pub event_id: String,
    pub segment: Option<String>,
    pub keyword: Option<String>,
    pub feed_side: Option<FeedSide>,
    pub feed_team_id: Option<String>,
    pub number: Option<i64>,
    /// Whether the number is held across sticky runs.
    pub locked: bool,
    /// The members, in their previous order.
    pub members: Vec<PreviousMember>,
    pub create_at_unix: Option<i64>,
    pub end_at_unix: Option<i64>,
    pub delete_at_unix: Option<i64>,
}

/// Everything a run needs to plan its channels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleInput {
    pub streams: Vec<MatchedStream>,
    /// Every event this run knows, by id. A previous channel whose event is
    /// missing here is removed as no longer matched.
    pub events: BTreeMap<String, Event>,
    pub previous: Vec<PreviousChannel>,
    /// Numbers used by channels this module does not own.
    pub occupied_numbers: BTreeSet<i64>,
    /// The local instant the reset gate reads, in unix seconds.
    pub now_unix: i64,
    /// When the daily re-layout last ran, unix seconds.
    pub last_reset_unix: Option<i64>,
    /// Whether a one-shot re-layout was armed.
    pub relayout_pending: bool,
    pub settings: LifecycleSettings,
}

/// The lifecycle configuration, with the stored defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct LifecycleSettings {
    pub timing: TimingSettings,
    /// The global duplicate mode; an exception keyword overrides it per stream.
    pub duplicate_mode: DuplicateMode,
    pub keywords: Vec<ExceptionKeyword>,
    /// Race-feed keywords per league, ahead of the global keywords.
    pub race_feed_keywords: BTreeMap<String, Vec<ExceptionKeyword>>,
    pub feed_separation: FeedSeparationSettings,
    pub ordering: OrderingSettings,
    pub group: GroupSettings,
    pub numbering: NumberingSettings,
    /// The event template catalog.
    pub templates: Vec<crate::templates::Template>,
    pub template_assignments: Vec<TemplateAssignment>,
    /// The template for an event no assignment covers.
    pub template_fallback: Option<String>,
    /// The `{exception_keyword}` value for a channel no keyword matched.
    pub untagged_keyword_label: Option<String>,
}

impl Default for LifecycleSettings {
    fn default() -> Self {
        Self {
            timing: TimingSettings::default(),
            duplicate_mode: DuplicateMode::Consolidate,
            keywords: Vec::new(),
            race_feed_keywords: BTreeMap::new(),
            feed_separation: FeedSeparationSettings::default(),
            ordering: OrderingSettings::default(),
            group: GroupSettings::default(),
            numbering: NumberingSettings::default(),
            templates: Vec::new(),
            template_assignments: Vec::new(),
            template_fallback: None,
            untagged_keyword_label: None,
        }
    }
}

/// One stream of a desired channel, in viewing order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMember {
    pub stream_key: String,
    pub stream_name: String,
    pub input_name: String,
    /// The computed ordering priority; lower is preferred.
    pub priority: i64,
    /// Whether this member was held in slot one because the event is live.
    pub live_pinned: bool,
}

/// The render inputs of a channel name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelNameInputs {
    pub league: String,
    pub sport: String,
    pub home_team: String,
    pub away_team: String,
    pub home_abbrev: String,
    pub away_abbrev: String,
    /// The matched keyword's label.
    pub keyword: Option<String>,
    /// The `{exception_keyword}` value: the keyword or the untagged label.
    pub keyword_display: String,
    pub segment: Option<String>,
    pub feed_side: Option<FeedSide>,
    /// The separated feed's team display name, when it is one of the sides.
    pub feed_team: Option<String>,
}

/// A channel the run wants.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedChannel {
    /// The stable id (tvg id).
    pub id: String,
    /// The event id with its segment.
    pub event_id: String,
    pub segment: Option<String>,
    pub keyword: Option<String>,
    pub feed_side: Option<FeedSide>,
    pub feed_team_id: Option<String>,
    /// The template that owns the channel, when one is configured.
    pub template: Option<EventTemplate>,
    pub name_inputs: ChannelNameInputs,
    /// The resolved channel group name.
    pub group: String,
    pub number: Option<i64>,
    /// Members in viewing order.
    pub members: Vec<ChannelMember>,
    pub event: Event,
    pub create_at_unix: i64,
    pub end_at_unix: i64,
    pub delete_at_unix: Option<i64>,
    /// Whether the event is inside its live window right now.
    pub live: bool,
    /// The member held in slot one because the event is live.
    pub live_pinned: Option<String>,
}

/// Why a matched stream did not become a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    /// The matched event is not in the run's event map.
    EventNotFound,
    /// The lifecycle timing or configuration excluded the event.
    Excluded(ExcludedReason),
    /// An exception keyword set to ignore matched the stream.
    KeywordIgnored(String),
    /// The duplicate mode ignored the stream because the channel already had it.
    DuplicateIgnored,
    /// The stream carries no side on a game with separated feeds.
    FeedUnlabelled,
    /// No number was free for the channel.
    NoChannelNumber,
}

impl DropReason {
    /// The stored name, matching the match-report vocabulary where one exists.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            DropReason::EventNotFound => "event_not_found",
            DropReason::Excluded(reason) => reason.as_str(),
            DropReason::KeywordIgnored(_) => "keyword_ignored",
            DropReason::DuplicateIgnored => "duplicate_ignored",
            DropReason::FeedUnlabelled => "unlabelled_feed",
            DropReason::NoChannelNumber => "no_channel_number",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(&self) -> String {
        match self {
            DropReason::EventNotFound => "No event data for the matched stream".to_string(),
            DropReason::Excluded(reason) => reason.display().to_string(),
            DropReason::KeywordIgnored(label) => format!("Exception keyword '{label}' set to ignore"),
            DropReason::DuplicateIgnored => "Duplicate stream ignored".to_string(),
            DropReason::FeedUnlabelled => "Stream has no side on a separated feed".to_string(),
            DropReason::NoChannelNumber => "No free channel number".to_string(),
        }
    }
}

/// One dropped stream or channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedChannel {
    pub stream_key: Option<String>,
    pub channel_id: Option<String>,
    pub event_id: String,
    pub stream_name: Option<String>,
    pub reason: DropReason,
}

impl DroppedChannel {
    fn stream(stream: &MatchedStream, reason: DropReason) -> Self {
        Self {
            stream_key: Some(stream.stream_key.clone()),
            channel_id: None,
            event_id: stream.event_id.clone(),
            stream_name: Some(stream.stream_name.clone()),
            reason,
        }
    }

    fn channel(id: &str, event_id: &str, reason: DropReason) -> Self {
        Self {
            stream_key: None,
            channel_id: Some(id.to_string()),
            event_id: event_id.to_string(),
            stream_name: None,
            reason,
        }
    }
}

/// Why a previous channel is no longer wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovalReason {
    EventPostponed,
    EventPast,
    BeforeWindow,
    EventFinal,
    /// The event was not matched this run, or is unknown.
    NoLongerMatched,
    /// Its streams play in other channels of the same event now.
    Replaced,
    /// No number was free for the channel.
    NoChannelNumber,
}

impl RemovalReason {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RemovalReason::EventPostponed => "event_postponed",
            RemovalReason::EventPast => "event_past",
            RemovalReason::BeforeWindow => "before_window",
            RemovalReason::EventFinal => "event_final",
            RemovalReason::NoLongerMatched => "no_longer_matched",
            RemovalReason::Replaced => "replaced",
            RemovalReason::NoChannelNumber => "no_channel_number",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(self) -> &'static str {
        match self {
            RemovalReason::EventPostponed => "Event is postponed",
            RemovalReason::EventPast => "Event already ended",
            RemovalReason::BeforeWindow => "Before create window",
            RemovalReason::EventFinal => "Event is final",
            RemovalReason::NoLongerMatched => "Event no longer matched",
            RemovalReason::Replaced => "Replaced by other channels of the event",
            RemovalReason::NoChannelNumber => "No free channel number",
        }
    }
}

/// A previous channel the run no longer wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedChannel {
    pub id: String,
    pub number: Option<i64>,
    pub reason: RemovalReason,
}

/// The plan of one run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecyclePlan {
    /// The desired channels, ordered by number.
    pub channels: Vec<PlannedChannel>,
    pub dropped: Vec<DroppedChannel>,
    pub removed: Vec<RemovedChannel>,
    pub numbering: NumberingOutcome,
}

impl LifecyclePlan {
    /// The ids of the desired channels.
    #[must_use]
    pub fn ids(&self) -> Vec<&str> { self.channels.iter().map(|channel| channel.id.as_str()).collect() }
}

#[derive(Debug, Clone)]
struct Draft {
    event: Event,
    event_id: String,
    segment: Option<String>,
    keyword: Option<String>,
    feed_side: Option<FeedSide>,
    feed_team_id: Option<String>,
    template: Option<EventTemplate>,
    create_at_unix: i64,
    end_at_unix: i64,
    delete_at_unix: Option<i64>,
    group: String,
    /// The stream key that makes a separate-mode channel unique.
    stream_discriminator: Option<String>,
    members: Vec<MatchedStream>,
}

/// Merges desired channels that resolved to the same id.
///
/// A lossy keyword slug makes two labels share an id (`4K HDR` and `4k-hdr`),
/// and the host rejects a result that carries the same id twice. Channels of
/// one event are folded into the first: their members join and the channel is
/// numbered once. Two different events that still collide keep both channels,
/// the later one suffixed with a digest of its event id.
fn merge_duplicate_ids(planned: Vec<PlannedChannel>) -> Vec<PlannedChannel> {
    let mut merged: Vec<PlannedChannel> = Vec::with_capacity(planned.len());
    let mut index_by_id: BTreeMap<String, usize> = BTreeMap::new();
    for mut channel in planned {
        match index_by_id.get(&channel.id).copied() {
            Some(index) if merged.get(index).is_some_and(|kept| kept.event_id == channel.event_id) => {
                if let Some(kept) = merged.get_mut(index) {
                    for member in channel.members.drain(..) {
                        let duplicate = kept.members.iter().any(|existing| {
                            existing.input_name == member.input_name && existing.stream_key == member.stream_key
                        });
                        if !duplicate {
                            kept.members.push(member);
                        }
                    }
                }
            }
            Some(_) => {
                let base = channel.id.clone();
                let mut tie = 0;
                let mut id = format!("{base}-{}", identity::label_discriminator(&channel.event_id));
                while index_by_id.contains_key(&id) && tie < 64 {
                    tie += 1;
                    id = format!("{base}-{}", identity::label_discriminator(&format!("{}|{tie}", channel.event_id)));
                }
                channel.id = id.clone();
                index_by_id.insert(id, merged.len());
                merged.push(channel);
            }
            None => {
                index_by_id.insert(channel.id.clone(), merged.len());
                merged.push(channel);
            }
        }
    }
    merged
}

fn season_type_name(season: Option<SeasonType>) -> Option<String> {
    season.map(|season| match season {
        SeasonType::Preseason => "preseason".to_string(),
        SeasonType::Regular => "regular".to_string(),
        SeasonType::Postseason => "postseason".to_string(),
        SeasonType::Offseason => "offseason".to_string(),
    })
}

fn keywords_for<'a>(
    cache: &'a mut BTreeMap<String, KeywordSet>,
    settings: &LifecycleSettings,
    league: &str,
) -> Option<&'a KeywordSet> {
    let key = league.trim().to_ascii_lowercase();
    if !cache.contains_key(&key) {
        let mut combined: Vec<ExceptionKeyword> = settings.race_feed_keywords.get(&key).cloned().unwrap_or_default();
        combined.extend(settings.keywords.iter().cloned());
        cache.insert(key.clone(), KeywordSet::new(&combined));
    }
    cache.get(&key)
}

fn configured_keyword<'a>(settings: &'a LifecycleSettings, league: &str, label: &str) -> Option<&'a ExceptionKeyword> {
    let league = league.trim().to_ascii_lowercase();
    settings
        .race_feed_keywords
        .get(&league)
        .into_iter()
        .flatten()
        .chain(settings.keywords.iter())
        .find(|keyword| keyword.enabled && keyword.label.eq_ignore_ascii_case(label))
}

fn feed_team_name(event: &Event, feed_team_id: Option<&str>) -> Option<String> {
    let team_id = feed_team_id?;
    if team_id == event.home.id {
        Some(event.home.display().to_string())
    } else if team_id == event.away.id {
        Some(event.away.display().to_string())
    } else {
        None
    }
}

fn build_name_inputs(
    event: &Event,
    segment: Option<&str>,
    keyword: Option<&str>,
    feed_side: Option<FeedSide>,
    feed_team_id: Option<&str>,
    untagged_label: Option<&str>,
) -> ChannelNameInputs {
    ChannelNameInputs {
        league: event.league.clone(),
        sport: event.sport.clone(),
        home_team: event.home.display().to_string(),
        away_team: event.away.display().to_string(),
        home_abbrev: event.home.abbreviation.clone(),
        away_abbrev: event.away.abbreviation.clone(),
        keyword: keyword.map(str::to_string),
        keyword_display: keyword_display_value(keyword, untagged_label),
        segment: segment.map(str::to_string),
        feed_side,
        feed_team: feed_team_name(event, feed_team_id),
    }
}

fn resolve_group_name(
    settings: &LifecycleSettings,
    resolver: &LaneResolver,
    event: &Event,
    segment: Option<&str>,
    keyword: Option<&str>,
) -> String {
    let season_type = season_type_name(event.season_type);
    let lane_key = crate::numbering::ChannelKey {
        sport: &event.sport,
        league: &event.league,
        home_team: event.home.display(),
        away_team: event.away.display(),
        season_type: season_type.as_deref(),
        segment,
        keyword,
        kind: Some(ChannelKind::Event),
    };
    let mut mode = settings.group.mode_for(&event.league).to_string();
    let mut static_group = settings.group.static_group.clone();
    if let Some(pin) = resolver.match_pin(&lane_key) {
        if let Some(pin_mode) = pin.channel_group_mode.as_deref() {
            mode = pin_mode.to_string();
        }
        if let Some(pin_static) = pin.channel_group_static.as_deref() {
            static_group = pin_static.to_string();
        }
    }
    let keyword_display = keyword_display_value(keyword, settings.untagged_keyword_label.as_deref());
    let context = GroupContext {
        sport: Some(event.sport.as_str()),
        league: Some(event.league.as_str()),
        exception_keyword: Some(keyword_display.as_str()),
    };
    groups::resolve_group(&mode, &static_group, &context)
}

fn segment_of_event_id(event_id: &str, base: &str) -> Option<String> {
    if event_id == base {
        return None;
    }
    event_id
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
}

/// Plans one run's channels.
#[must_use]
pub fn plan_channels(input: LifecycleInput) -> LifecyclePlan {
    let LifecycleInput {
        streams,
        events,
        previous,
        occupied_numbers,
        now_unix,
        last_reset_unix,
        relayout_pending,
        settings,
    } = input;
    let ordering = OrderingEngine::new(&settings.ordering);
    let resolver = LaneResolver::new(&settings.numbering);
    let previous_by_id: BTreeMap<&str, &PreviousChannel> =
        previous.iter().map(|channel| (channel.id.as_str(), channel)).collect();
    let mut keyword_sets: BTreeMap<String, KeywordSet> = BTreeMap::new();
    let mut draft_index: BTreeMap<ChannelIdentity, usize> = BTreeMap::new();
    let mut drafts: Vec<Draft> = Vec::new();
    let mut dropped: Vec<DroppedChannel> = Vec::new();

    let mut separated_events: BTreeSet<String> = BTreeSet::new();
    if settings.feed_separation.enabled {
        for stream in &streams {
            if stream.feed_side.is_none() {
                continue;
            }
            if let Some(event) = events.get(&stream.event_id) {
                if settings.feed_separation.applies_to(&event.sport) {
                    separated_events.insert(event.id.clone());
                }
            }
        }
    }

    for stream in &streams {
        let Some(event) = events.get(&stream.event_id) else {
            dropped.push(DroppedChannel::stream(stream, DropReason::EventNotFound));
            continue;
        };
        let Some(keyword_set) = keywords_for(&mut keyword_sets, &settings, &event.league) else {
            continue;
        };
        let event_text = event_identity_text(event);
        let matched_keyword: Option<KeywordMatch> =
            match stream.keyword.as_deref().map(str::trim).filter(|label| !label.is_empty()) {
                Some(label) => Some(match configured_keyword(&settings, &event.league, label) {
                    Some(keyword) => KeywordMatch { label: keyword.label.clone(), behavior: keyword.behavior },
                    None => KeywordMatch { label: label.to_string(), behavior: settings.duplicate_mode },
                }),
                None => keyword_set.match_stream(
                    Some(&stream.stream_key),
                    &stream.stream_name,
                    &event_text,
                    stream.program_title.as_deref(),
                    Some(&stream.group),
                ),
            };
        let keyword_label = matched_keyword.as_ref().map(|keyword| keyword.label.clone());
        if let Some(keyword) = matched_keyword.as_ref() {
            if keyword.behavior == DuplicateMode::Ignore {
                dropped.push(DroppedChannel::stream(stream, DropReason::KeywordIgnored(keyword.label.clone())));
                continue;
            }
        }
        let mode = matched_keyword.as_ref().map_or(settings.duplicate_mode, |keyword| keyword.behavior);
        let template = assignment::resolve_event_template(
            &settings.template_assignments,
            &settings.templates,
            settings.template_fallback.as_deref(),
            &event.sport,
            &event.league,
        );
        let template_required = !settings.template_assignments.is_empty() || settings.template_fallback.is_some();
        if template.is_none() && template_required {
            dropped.push(DroppedChannel::stream(stream, DropReason::Excluded(ExcludedReason::NoEventTemplate)));
            continue;
        }
        let duration_override = template.as_ref().and_then(|template| template.duration_override);
        let window = timing::lifecycle_window(event, duration_override, stream.segment.as_deref(), &settings.timing);
        if let Some(reason) = timing::categorize_event_timing(
            event,
            duration_override,
            stream.segment.as_deref(),
            &settings.timing,
            now_unix,
        ) {
            dropped.push(DroppedChannel::stream(stream, DropReason::Excluded(reason)));
            continue;
        }
        // The session's own window refines the event-level verdict: a race-day
        // channel does not open while only Friday practice is inside its window.
        if now_unix < window.create_at_unix {
            dropped.push(DroppedChannel::stream(stream, DropReason::Excluded(ExcludedReason::BeforeWindow)));
            continue;
        }
        let separated = settings.feed_separation.applies_to(&event.sport);
        let feed_team_id =
            if separated { stream.feed_team_id.clone().filter(|team| !team.trim().is_empty()) } else { None };
        if separated
            && settings.feed_separation.unlabeled == UnlabeledStreams::Ignore
            && separated_events.contains(&event.id)
            && stream.feed_side.is_none()
        {
            dropped.push(DroppedChannel::stream(stream, DropReason::FeedUnlabelled));
            continue;
        }
        let effective_id = effective_event_id(&event.id, stream.segment.as_deref());
        let base_identity = ChannelIdentity {
            event_id: effective_id.clone(),
            keyword: keyword_label.clone(),
            feed_team_id: feed_team_id.clone(),
            stream_key: None,
        };
        let identity = if mode == DuplicateMode::Separate {
            ChannelIdentity { stream_key: Some(stream.stream_key.clone()), ..base_identity.clone() }
        } else {
            base_identity.clone()
        };
        if let Some(index) = draft_index.get(&identity).copied() {
            if mode == DuplicateMode::Ignore {
                dropped.push(DroppedChannel::stream(stream, DropReason::DuplicateIgnored));
                continue;
            }
            if let Some(draft) = drafts.get_mut(index) {
                draft.members.push(stream.clone());
            }
            continue;
        }
        let group =
            resolve_group_name(&settings, &resolver, event, stream.segment.as_deref(), keyword_label.as_deref());
        // The desired list is keyed by the stable id, so a separate-mode
        // channel keeps the stream key in its id even when the keyword already
        // separates it: two streams of one keyword are still two channels.
        let stream_discriminator = (mode == DuplicateMode::Separate).then(|| stream.stream_key.clone());
        draft_index.insert(identity.clone(), drafts.len());
        drafts.push(Draft {
            event: event.clone(),
            event_id: effective_id,
            segment: stream.segment.clone(),
            keyword: keyword_label,
            // The channel side labels the channel only when feeds split.
            // Ordering still reads the side of each member stream.
            feed_side: if separated { stream.feed_side } else { None },
            feed_team_id,
            template,
            create_at_unix: window.create_at_unix,
            end_at_unix: window.end_at_unix,
            delete_at_unix: window.delete_at_unix,
            group,
            stream_discriminator,
            members: vec![stream.clone()],
        });
    }

    let mut planned: Vec<PlannedChannel> = Vec::new();
    for draft in drafts {
        let base_id = event_tvg_id(
            &draft.event.id,
            draft.segment.as_deref(),
            draft.keyword.as_deref(),
            draft.feed_team_id.as_deref(),
        );
        let id = match draft.stream_discriminator.as_deref().and_then(identity::keyword_id_part) {
            Some(part) => format!("{base_id}-stream-{part}"),
            None => base_id,
        };
        let previous_channel = previous_by_id.get(id.as_str());
        let start =
            timing::segment_start_unix(&draft.event, draft.segment.as_deref()).unwrap_or(draft.event.start_unix);
        let in_progress = timing::event_in_progress(
            Some(start),
            Some(draft.end_at_unix),
            Some(draft.event.status.state),
            &draft.event.sport,
            &settings.timing,
            now_unix,
        );
        let live = settings.ordering.pin_top_stream_while_live
            && timing::is_channel_event_live(Some(start), draft.delete_at_unix, now_unix);
        let provider = if draft.event.home.provider.is_empty() {
            draft.event.away.provider.as_str()
        } else {
            draft.event.home.provider.as_str()
        };
        let season_type = season_type_name(draft.event.season_type);
        let facts: Vec<StreamFacts> = draft
            .members
            .iter()
            .map(|stream| StreamFacts {
                stream_key: &stream.stream_key,
                stream_name: &stream.stream_name,
                input_name: &stream.input_name,
                group: &stream.group,
                match_type: stream.match_type,
                match_method: stream.match_method.as_deref(),
                provider,
                sport: &draft.event.sport,
                league: &draft.event.league,
                feed_team_id: stream.feed_team_id.as_deref(),
                feed_side: stream.feed_side,
                game: ordering::GameFacts {
                    season_type: season_type.clone(),
                    has_local_broadcast: stream.local_broadcast.or_else(|| ordering::has_local_broadcast(&draft.event)),
                },
            })
            .collect();
        let order = ordering.order(&facts);
        let mut members: Vec<ChannelMember> = order
            .iter()
            .filter_map(|index| draft.members.get(*index))
            .map(|stream| ChannelMember {
                stream_key: stream.stream_key.clone(),
                stream_name: stream.stream_name.clone(),
                input_name: stream.input_name.clone(),
                priority: ordering.priority(&StreamFacts {
                    stream_key: &stream.stream_key,
                    stream_name: &stream.stream_name,
                    input_name: &stream.input_name,
                    group: &stream.group,
                    match_type: stream.match_type,
                    match_method: stream.match_method.as_deref(),
                    provider,
                    sport: &draft.event.sport,
                    league: &draft.event.league,
                    feed_team_id: stream.feed_team_id.as_deref(),
                    feed_side: stream.feed_side,
                    game: ordering::GameFacts {
                        season_type: season_type.clone(),
                        has_local_broadcast: stream
                            .local_broadcast
                            .or_else(|| ordering::has_local_broadcast(&draft.event)),
                    },
                }),
                live_pinned: false,
            })
            .collect();
        if in_progress {
            if let Some(previous_channel) = previous_channel {
                for previous in &previous_channel.members {
                    let kept = members
                        .iter()
                        .any(|member| member.input_name == previous.input && member.stream_key == previous.stream_key);
                    if kept {
                        continue;
                    }
                    members.push(ChannelMember {
                        stream_key: previous.stream_key.clone(),
                        stream_name: String::new(),
                        input_name: previous.input.clone(),
                        priority: NO_MATCH_PRIORITY,
                        live_pinned: false,
                    });
                }
            }
        }
        let mut live_pinned: Option<String> = None;
        if live {
            if let Some(first) = previous_channel.and_then(|channel| channel.members.first()) {
                if let Some(position) = members
                    .iter()
                    .position(|member| member.input_name == first.input && member.stream_key == first.stream_key)
                {
                    let mut member = members.remove(position);
                    member.live_pinned = true;
                    live_pinned = Some(member.stream_key.clone());
                    members.insert(0, member);
                }
            }
        }
        let name_inputs = build_name_inputs(
            &draft.event,
            draft.segment.as_deref(),
            draft.keyword.as_deref(),
            draft.feed_side,
            draft.feed_team_id.as_deref(),
            settings.untagged_keyword_label.as_deref(),
        );
        planned.push(PlannedChannel {
            id,
            event_id: draft.event_id,
            segment: draft.segment.clone(),
            keyword: draft.keyword.clone(),
            feed_side: draft.feed_side,
            feed_team_id: draft.feed_team_id,
            template: draft.template,
            name_inputs,
            group: draft.group,
            number: None,
            members,
            event: draft.event,
            create_at_unix: draft.create_at_unix,
            end_at_unix: draft.end_at_unix,
            delete_at_unix: draft.delete_at_unix,
            live,
            live_pinned,
        });
    }

    let mut planned = merge_duplicate_ids(planned);

    // A previous channel this run did not match stays wanted until its delete
    // time; the desired list must carry it or the host would drop it early.
    let planned_ids: BTreeSet<String> = planned.iter().map(|channel| channel.id.clone()).collect();
    // Which event each stream plays for in this run. A previous channel whose
    // stream moved to another channel of the same event was replaced, for
    // example by its home and away feeds, and must not stay next to them.
    // A stream key is unique only within its input, so the input is part of the key.
    let planned_streams: BTreeSet<(String, String, String)> = planned
        .iter()
        .flat_map(|channel| {
            let event = identity::base_event_id(&channel.event_id).to_string();
            channel
                .members
                .iter()
                .map(move |member| (event.clone(), member.input_name.clone(), member.stream_key.clone()))
        })
        .collect();
    let previous_ids: BTreeSet<&str> = previous.iter().map(|channel| channel.id.as_str()).collect();
    let mut removals: Vec<RemovedChannel> = Vec::new();
    for channel in &previous {
        if planned_ids.contains(&channel.id) {
            continue;
        }
        let base = identity::base_event_id(&channel.event_id).to_string();
        if channel
            .members
            .iter()
            .any(|member| planned_streams.contains(&(base.clone(), member.input.clone(), member.stream_key.clone())))
        {
            removals.push(RemovedChannel {
                id: channel.id.clone(),
                number: channel.number,
                reason: RemovalReason::Replaced,
            });
            continue;
        }
        let by_base = events.get(&base);
        let Some(event) = by_base.or_else(|| events.get(&channel.event_id)) else {
            removals.push(RemovedChannel {
                id: channel.id.clone(),
                number: channel.number,
                reason: RemovalReason::NoLongerMatched,
            });
            continue;
        };
        let segment = if by_base.is_some() {
            channel.segment.clone().or_else(|| segment_of_event_id(&channel.event_id, &base))
        } else {
            channel.segment.clone()
        };
        if !settings.timing.create_postponed && crate::filler::is_event_postponed(event) {
            removals.push(RemovedChannel {
                id: channel.id.clone(),
                number: channel.number,
                reason: RemovalReason::EventPostponed,
            });
            continue;
        }
        let template = assignment::resolve_event_template(
            &settings.template_assignments,
            &settings.templates,
            settings.template_fallback.as_deref(),
            &event.sport,
            &event.league,
        );
        let duration_override = template.as_ref().and_then(|template| template.duration_override);
        // The event is known here, so its current window is the truth: a
        // rescheduled event heals on the first run that sees the new start.
        // The stored instants only stand in when no window can be derived.
        let window = timing::lifecycle_window(event, duration_override, segment.as_deref(), &settings.timing);
        let delete_at = window.delete_at_unix.or(channel.delete_at_unix);
        if delete_at.is_some_and(|delete_at| now_unix >= delete_at) {
            removals.push(RemovedChannel {
                id: channel.id.clone(),
                number: channel.number,
                reason: RemovalReason::EventPast,
            });
            continue;
        }
        if channel.members.is_empty() {
            removals.push(RemovedChannel {
                id: channel.id.clone(),
                number: channel.number,
                reason: RemovalReason::NoLongerMatched,
            });
            continue;
        }
        let start = timing::segment_start_unix(event, segment.as_deref()).unwrap_or(event.start_unix);
        planned.push(PlannedChannel {
            id: channel.id.clone(),
            event_id: channel.event_id.clone(),
            segment: segment.clone(),
            keyword: channel.keyword.clone(),
            feed_side: channel.feed_side,
            feed_team_id: channel.feed_team_id.clone(),
            template,
            name_inputs: build_name_inputs(
                event,
                segment.as_deref(),
                channel.keyword.as_deref(),
                channel.feed_side,
                channel.feed_team_id.as_deref(),
                settings.untagged_keyword_label.as_deref(),
            ),
            group: resolve_group_name(&settings, &resolver, event, segment.as_deref(), channel.keyword.as_deref()),
            number: channel.number,
            members: channel
                .members
                .iter()
                .map(|previous| ChannelMember {
                    stream_key: previous.stream_key.clone(),
                    stream_name: String::new(),
                    input_name: previous.input.clone(),
                    priority: NO_MATCH_PRIORITY,
                    live_pinned: false,
                })
                .collect(),
            event: event.clone(),
            create_at_unix: window.create_at_unix,
            end_at_unix: window.end_at_unix,
            delete_at_unix: delete_at,
            live: timing::is_channel_event_live(Some(start), delete_at, now_unix),
            live_pinned: None,
        });
    }

    let numbering_channels: Vec<NumberingChannel> = planned
        .iter()
        .map(|channel| NumberingChannel {
            id: channel.id.clone(),
            event_id: channel.event_id.clone(),
            event_start_unix: Some(
                timing::segment_start_unix(&channel.event, channel.segment.as_deref())
                    .unwrap_or(channel.event.start_unix),
            ),
            sport: channel.event.sport.clone(),
            league: channel.event.league.clone(),
            home_team: channel.event.home.display().to_string(),
            away_team: channel.event.away.display().to_string(),
            keyword: channel.keyword.clone(),
            season_type: season_type_name(channel.event.season_type),
            segment: channel.segment.clone(),
            kind: Some(ChannelKind::Event),
        })
        .collect();
    let previous_numbers: BTreeMap<String, PreviousNumber> = previous
        .iter()
        .map(|channel| (channel.id.clone(), PreviousNumber { number: channel.number, locked: channel.locked }))
        .collect();
    let force_reset = should_run_reset(&settings.numbering, now_unix, last_reset_unix, relayout_pending);
    let outcome =
        assign_numbers(&settings.numbering, &numbering_channels, &previous_numbers, &occupied_numbers, force_reset);
    for channel in &mut planned {
        channel.number = outcome.number_of(&channel.id);
    }
    let mut kept: Vec<PlannedChannel> = Vec::new();
    for channel in planned {
        if channel.number.is_some() {
            kept.push(channel);
        } else {
            dropped.push(DroppedChannel::channel(&channel.id, &channel.event_id, DropReason::NoChannelNumber));
            if previous_ids.contains(channel.id.as_str()) {
                removals.push(RemovedChannel {
                    id: channel.id.clone(),
                    number: channel.number,
                    reason: RemovalReason::NoChannelNumber,
                });
            }
        }
    }
    kept.sort_by(|left, right| left.number.cmp(&right.number).then_with(|| left.id.cmp(&right.id)));
    removals.sort_by(|left, right| left.id.cmp(&right.id));

    LifecyclePlan { channels: kept, dropped, removed: removals, numbering: outcome }
}

#[cfg(test)]
mod tests;
