//! The stream matcher: classify one stream, route it to the right scorer, and
//! remember the verdict.
//!
//! The flow per stream is:
//!
//! | Step | What happens |
//! | --- | --- |
//! | classify | the stream name becomes a category, two sides, a league hint |
//! | skip | a stream the user pinned as skipped stays skipped |
//! | negative cache | a recent stable failure is replayed without re-scoring |
//! | positive cache | a validated cached match is returned |
//! | route | team, team-only, card, racing, tennis and All-Star streams are scored |
//! | remember | a match, or a stable failure, is stored under the stream fingerprint |
//!
//! Events arrive as an input map (`league -> events`); no provider call is made
//! here. The caches are plain data with serde support so a later layer can
//! persist them.

use crate::{
    matching::{
        candidate_index::CandidateTokenIndex,
        classifier::{classify_stream, ClassifiedStream, ClassifyOptions, CustomRegexConfig, StreamCategory},
        detection::DetectionKeywords,
        event_matcher::match_event_card,
        feed::resolve_event_feed_side,
        identity::{TaughtTeam, TeamIdentityIndex},
        racing_matcher::{match_racing, RacingSettings},
        result::{FailedReason, FilteredReason, MatchMethod, MatchOutcome, ResultCategory},
        team_matcher::{match_all_star, Candidate, TeamMatchContext, TeamMatchSettings, TeamMatcher, UserAlias},
        tennis_matcher::{match_feed, match_tennis, TennisSettings},
    },
    model::{Event, EventType},
};
use chrono::NaiveDate;
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// The stored event id of a failed match.
pub const FAILED_MATCH_EVENT_ID: &str = "__FAILED__";
/// The stored event id of a stream the user skipped.
pub const USER_SKIPPED_EVENT_ID: &str = "__SKIPPED__";

const PURGE_AFTER_GENERATIONS: u64 = 5;
const PURGE_FAILED_AFTER_GENERATIONS: u64 = 2;

/// The cache fingerprint of one stream in one group: the first 16 hex digits of
/// the SHA-256 of `group_id:stream_id:stream_name`, so a renamed stream is a
/// different entry.
#[must_use]
pub fn compute_fingerprint(group_id: i64, stream_id: i64, stream_name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{group_id}:{stream_id}:{stream_name}").as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// One remembered verdict: the event id and league a stream matched, plus the
/// flags the replay needs. The event itself is not stored — the replay resolves
/// it from the pool and re-checks it against these instants.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamCacheEntry {
    /// The event id, or one of the sentinels.
    pub event_id: String,
    /// The league the match was found in.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub league: String,
    /// The event start the verdict was made for: a moved kickoff is a new match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_start_unix: Option<i64>,
    /// The session starts of the event, when it has sessions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_start_unix: Vec<i64>,
    /// The event a user pinned, so a pin survives the pool losing the event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_event: Option<Box<Event>>,
    /// The method the match was originally made with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_method: Option<String>,
    /// A user correction is pinned: never overwritten, never purged.
    #[serde(default, skip_serializing_if = "is_false")]
    pub user_corrected: bool,
    /// For a remembered failure, the reason it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_reason: Option<String>,
    /// For a remembered failure that depends on the day's window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_date: Option<String>,
    /// The schedule/team fingerprint a failure was evaluated against. A failure
    /// whose fingerprint no longer matches the current data is discarded before
    /// it can short-circuit the scorer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_fingerprint: Option<String>,
    #[serde(default)]
    pub last_seen_generation: u64,
}

const fn is_false(value: &bool) -> bool { !*value }

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(value: &u64) -> bool { *value == 0 }

/// The stream match cache: fingerprint -> verdict.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamMatchCache {
    #[serde(default)]
    entries: BTreeMap<String, StreamCacheEntry>,
    /// The invalidation epoch the cache was saved under; a blob from an older
    /// epoch loses its unpinned entries on load.
    #[serde(default, skip_serializing_if = "is_zero")]
    epoch: u64,
}

impl StreamMatchCache {
    #[must_use]
    pub fn new() -> Self { Self::default() }

    /// The remembered verdict for a fingerprint.
    #[must_use]
    pub fn get(&self, fingerprint: &str) -> Option<&StreamCacheEntry> { self.entries.get(fingerprint) }

    /// Whether the user pinned this stream as skipped.
    #[must_use]
    pub fn is_user_skipped(&self, fingerprint: &str) -> bool {
        self.get(fingerprint).is_some_and(|entry| entry.user_corrected && entry.event_id == USER_SKIPPED_EVENT_ID)
    }

    /// The invalidation epoch the cache was loaded under.
    #[must_use]
    pub const fn epoch(&self) -> u64 { self.epoch }

    /// Records the invalidation epoch the cache belongs to.
    pub const fn set_epoch(&mut self, epoch: u64) { self.epoch = epoch; }

    /// The number of remembered verdicts.
    #[must_use]
    pub fn len(&self) -> usize { self.entries.len() }

    /// Whether nothing is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    /// Every entry, for persistence by the caller.
    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, StreamCacheEntry> { &self.entries }

    /// Stores a successful match. A user correction is never overwritten.
    pub fn set_match(
        &mut self,
        fingerprint: &str,
        event: &Event,
        league: &str,
        match_method: MatchMethod,
        generation: u64,
    ) {
        if self.entries.get(fingerprint).is_some_and(|entry| entry.user_corrected) {
            return;
        }
        self.entries.insert(
            fingerprint.to_string(),
            StreamCacheEntry {
                event_id: event.id.clone(),
                league: league.to_string(),
                event_start_unix: Some(event.start_unix),
                session_start_unix: event.sessions.iter().map(|session| session.start_unix).collect(),
                pinned_event: None,
                match_method: Some(match_method.as_str().to_string()),
                user_corrected: false,
                failed_reason: None,
                target_date: None,
                data_fingerprint: None,
                last_seen_generation: generation,
            },
        );
    }

    /// Stores a failure.
    pub fn set_failed(
        &mut self,
        fingerprint: &str,
        reason: FailedReason,
        target_date: Option<NaiveDate>,
        generation: u64,
        data_fingerprint: &str,
    ) {
        if self.entries.get(fingerprint).is_some_and(|entry| entry.user_corrected) {
            return;
        }
        self.entries.insert(
            fingerprint.to_string(),
            StreamCacheEntry {
                event_id: FAILED_MATCH_EVENT_ID.to_string(),
                league: String::new(),
                event_start_unix: None,
                session_start_unix: Vec::new(),
                pinned_event: None,
                match_method: Some("no_match".to_string()),
                user_corrected: false,
                failed_reason: Some(reason.as_str().to_string()),
                target_date: target_date.map(|date| date.to_string()),
                data_fingerprint: Some(data_fingerprint.to_string()),
                last_seen_generation: generation,
            },
        );
    }

    /// Pins a user correction, or a user skip when `event` is `None`.
    pub fn set_user_correction(&mut self, fingerprint: &str, event: Option<&Event>, league: Option<&str>) {
        let (event_id, stored_event, stored_league) = match event {
            Some(event) => {
                (event.id.clone(), Some(Box::new(event.clone())), league.unwrap_or(&event.league).to_string())
            }
            None => (USER_SKIPPED_EVENT_ID.to_string(), None, USER_SKIPPED_EVENT_ID.to_string()),
        };
        self.entries.insert(
            fingerprint.to_string(),
            StreamCacheEntry {
                event_id,
                league: stored_league,
                event_start_unix: stored_event.as_ref().map(|event| event.start_unix),
                session_start_unix: stored_event
                    .as_ref()
                    .map(|event| event.sessions.iter().map(|session| session.start_unix).collect())
                    .unwrap_or_default(),
                pinned_event: stored_event,
                match_method: Some(MatchMethod::UserCorrected.as_str().to_string()),
                user_corrected: true,
                failed_reason: None,
                target_date: None,
                data_fingerprint: None,
                last_seen_generation: 0,
            },
        );
    }

    /// Marks an entry as seen in this generation.
    pub fn touch(&mut self, fingerprint: &str, generation: u64) {
        if let Some(entry) = self.entries.get_mut(fingerprint) {
            entry.last_seen_generation = generation;
        }
    }

    /// Drops one entry.
    pub fn delete(&mut self, fingerprint: &str) -> bool { self.entries.remove(fingerprint).is_some() }

    /// Drops the remembered failures, leaving matches and pins.
    pub fn clear_failed(&mut self) -> usize {
        let doomed: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.event_id == FAILED_MATCH_EVENT_ID && !entry.user_corrected)
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect();
        for fingerprint in &doomed {
            self.entries.remove(fingerprint);
        }
        doomed.len()
    }

    /// Drops entries not seen recently. Failures expire faster than matches;
    /// user corrections never expire.
    pub fn purge_stale(&mut self, current_generation: u64) -> usize {
        let failed_before = current_generation.saturating_sub(PURGE_FAILED_AFTER_GENERATIONS);
        let match_before = current_generation.saturating_sub(PURGE_AFTER_GENERATIONS);
        let doomed: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                if entry.user_corrected {
                    return false;
                }
                if entry.event_id == FAILED_MATCH_EVENT_ID {
                    entry.last_seen_generation < failed_before
                } else {
                    entry.last_seen_generation < match_before
                }
            })
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect();
        for fingerprint in &doomed {
            self.entries.remove(fingerprint);
        }
        doomed.len()
    }
}

/// The reasons whose verdict is stable enough to replay from the cache.
///
/// An allowlist, never a denylist: a reason missing here is simply not cached,
/// so adding a reason can never start suppressing matches. `EventBeyondWindow`
/// and `FixtureLeagueNotSubscribed` are deliberately absent — both flip the
/// moment the configuration or the day changes.
const CACHEABLE_FAILED_REASONS: [FailedReason; 7] = [
    FailedReason::Team1NotFound,
    FailedReason::Team2NotFound,
    FailedReason::BothTeamsNotFound,
    FailedReason::FixtureNotInLeague,
    FailedReason::NoEventFound,
    FailedReason::NoTennisMatch,
    FailedReason::TennisMatchupUnknown,
];

fn is_cacheable_failure(reason: FailedReason) -> bool { CACHEABLE_FAILED_REASONS.contains(&reason) }

/// Everything one matcher run needs, besides the events and the team index.
#[derive(Debug, Clone, PartialEq)]
pub struct MatcherConfig {
    pub group_id: i64,
    /// The cache generation this run writes.
    pub generation: u64,
    /// The leagues this group searches.
    pub search_leagues: Vec<String>,
    /// The leagues this group subscribes to, when narrower than the search.
    pub include_leagues: Option<BTreeSet<String>>,
    pub team_match: TeamMatchSettings,
    /// Whether single-team branded streams are matched.
    pub team_streams_enabled: bool,
    /// Whether stream names identify events at all.
    pub name_match_enabled: bool,
    /// The group's timezone: which calendar day an event belongs to.
    pub user_tz: Tz,
    /// The timezone the stream's own date and clock are written in.
    pub stream_tz: Option<Tz>,
    /// Whether stable failures are remembered between runs.
    pub negative_cache_enabled: bool,
    /// The fingerprint of the schedules and team data a failure is evaluated
    /// against. A remembered failure from another fingerprint is discarded.
    pub data_fingerprint: String,
    /// Whether the identity index learns the teams of the event pool. A pool of
    /// synthetic or foreign events is not evidence about who plays where, so a
    /// caller matching one can turn this off.
    pub learn_from_events: bool,
    /// Whether the token index narrows the events a team stream is scored
    /// against. Narrowing removes only events that share no word with the
    /// stream, so it cannot change a match; it can be turned off to measure
    /// the full scan against the narrowed one.
    pub narrow_candidates: bool,
    /// Tuning for racing event matching.
    pub racing: RacingSettings,
    /// Tuning for tennis matching.
    pub tennis: TennisSettings,
    /// Per-sport durations, for session and segment windows.
    pub sport_durations: BTreeMap<String, f64>,
    /// Extra whole terms that name the home feed.
    pub feed_home_terms: Vec<String>,
    /// Extra whole terms that name the away feed.
    pub feed_away_terms: Vec<String>,
}

impl Default for MatcherConfig {
    fn default() -> Self {
        Self {
            group_id: 1,
            generation: 1,
            search_leagues: Vec::new(),
            include_leagues: None,
            team_match: TeamMatchSettings::default(),
            team_streams_enabled: false,
            name_match_enabled: true,
            user_tz: chrono_tz::UTC,
            stream_tz: None,
            negative_cache_enabled: true,
            data_fingerprint: String::new(),
            learn_from_events: true,
            narrow_candidates: true,
            racing: RacingSettings::default(),
            tennis: TennisSettings::default(),
            sport_durations: BTreeMap::new(),
            feed_home_terms: Vec::new(),
            feed_away_terms: Vec::new(),
        }
    }
}

/// Matches stream names against the events of the leagues a group searches.
pub struct StreamMatcher<'a> {
    config: MatcherConfig,
    identity: Option<TeamIdentityIndex>,
    user_aliases: &'a [UserAlias],
    keywords: &'a DetectionKeywords,
    /// Per-source extraction patterns, when the source configures them.
    custom_regex: Option<CustomRegexConfig>,
    /// `league -> events`, the run's candidate pool.
    events: BTreeMap<String, Vec<Event>>,
    /// The token index over the whole pool, built once per run.
    team_index: TeamCandidateIndex,
    cache: StreamMatchCache,
}

/// The token index over a candidate pool, together with the pool keys it was
/// built from.
///
/// A shortlist is narrowed only when every candidate in it belongs to this
/// pool, so positions from the index can never drop an event the index never
/// saw.
struct TeamCandidateIndex {
    index: CandidateTokenIndex,
    /// `(league, event id)` of every indexed event, in pool order.
    keys: Vec<(String, String)>,
    /// The indexed event ids of each league.
    plan: BTreeMap<String, BTreeSet<String>>,
}

impl TeamCandidateIndex {
    fn build(events: &BTreeMap<String, Vec<Event>>) -> Self {
        let mut keys = Vec::new();
        let mut plan: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (league, league_events) in events {
            for event in league_events {
                keys.push((league.clone(), event.id.clone()));
                plan.entry(league.clone()).or_default().insert(event.id.clone());
            }
        }
        Self { index: CandidateTokenIndex::from_events(events.values().flatten()), keys, plan }
    }

    /// Whether every candidate of `candidates` came from the indexed pool.
    fn covers(&self, candidates: &[Candidate<'_>]) -> bool {
        candidates
            .iter()
            .all(|candidate| self.plan.get(candidate.league).is_some_and(|ids| ids.contains(&candidate.event.id)))
    }

    /// The `(league, event id)` keys of the events sharing a token with
    /// `tokens`, or `None` when the index cannot speak.
    fn narrowed_keys(&self, tokens: &BTreeSet<String>) -> Option<BTreeSet<(&str, &str)>> {
        let positions = self.index.positions(tokens)?;
        Some(
            positions
                .iter()
                .filter_map(|position| self.keys.get(*position))
                .map(|(league, id)| (league.as_str(), id.as_str()))
                .collect(),
        )
    }
}

/// The event type most of the searched leagues carry. Unknown league codes
/// count as team-vs-team, the safest default.
pub(crate) fn dominant_event_type(search_leagues: &[String]) -> Option<EventType> {
    let mut team = 0usize;
    let mut card = 0usize;
    let mut event = 0usize;
    for league in search_leagues {
        match league_event_type(league) {
            Some(EventType::EventCard) => card += 1,
            Some(EventType::Event) => event += 1,
            _ => team += 1,
        }
    }
    if card > team && card >= event {
        Some(EventType::EventCard)
    } else if event > team && event > card {
        Some(EventType::Event)
    } else {
        Some(EventType::TeamVsTeam)
    }
}

/// The dominant sport among the group's event-typed leagues.
pub(crate) fn dominant_event_sport(search_leagues: &[String]) -> Option<&'static str> {
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for league in search_leagues {
        if league_event_type(league) == Some(EventType::Event) {
            if let Some(sport) = league_sport(league) {
                *counts.entry(sport).or_default() += 1;
            }
        }
    }
    counts.into_iter().max_by_key(|(_, count)| *count).map(|(sport, _)| sport)
}

/// Classification options that know a source's dominant league shape.
#[must_use]
pub(crate) fn classify_options_for<'a>(
    target_date: NaiveDate,
    search_leagues: &[String],
    keywords: &'a DetectionKeywords,
    custom_regex: Option<&'a CustomRegexConfig>,
    feed_home_terms: &'a [String],
    feed_away_terms: &'a [String],
) -> ClassifyOptions<'a> {
    let mut options = ClassifyOptions::new(target_date).with_keywords(keywords);
    if let Some(custom_regex) = custom_regex {
        options = options.with_custom_regex(custom_regex);
    }
    if let Some(sport) = dominant_event_sport(search_leagues) {
        options = options.with_event_league_sport(sport);
    }
    if let Some(event_type) = dominant_event_type(search_leagues) {
        options = options.with_event_type(event_type);
    }
    options.with_feed_terms(feed_home_terms, feed_away_terms)
}

impl<'a> StreamMatcher<'a> {
    /// Builds a matcher and teaches its identity index the teams of the events
    /// in hand: a team with a game in a league plays in that league, under the
    /// names the event gives it.
    #[must_use]
    pub fn new(
        config: MatcherConfig,
        identity: Option<TeamIdentityIndex>,
        user_aliases: &'a [UserAlias],
        keywords: &'a DetectionKeywords,
        events: BTreeMap<String, Vec<Event>>,
        cache: StreamMatchCache,
    ) -> Self {
        let mut identity = identity;
        if config.learn_from_events {
            if let Some(index) = identity.as_mut() {
                let taught = taught_teams(events.values().flatten());
                if !taught.is_empty() {
                    index.learn(&taught);
                }
            }
        }
        let team_index = TeamCandidateIndex::build(&events);
        Self { config, identity, user_aliases, keywords, custom_regex: None, events, team_index, cache }
    }

    /// Classifies streams with `custom_regex`. A format the caller has already
    /// learned from the source's stream names is treated as declared, so its
    /// dates are trusted rather than guessed.
    #[must_use]
    pub fn with_custom_regex(mut self, custom_regex: CustomRegexConfig) -> Self {
        self.custom_regex = Some(custom_regex);
        self
    }

    /// The matcher's configuration.
    #[must_use]
    pub fn config(&self) -> &MatcherConfig { &self.config }

    /// The matcher's cache, for persistence by the caller.
    #[must_use]
    pub fn cache(&self) -> &StreamMatchCache { &self.cache }

    /// The matcher's cache, for the caller to load persisted entries.
    pub fn cache_mut(&mut self) -> &mut StreamMatchCache { &mut self.cache }

    fn team_settings(&self) -> TeamMatchSettings {
        let mut settings = self.config.team_match.clone();
        if settings.include_leagues.is_none() {
            settings.include_leagues = self.config.include_leagues.clone();
        }
        settings
    }

    fn team_matcher<'b>(&'b self, settings: &'b TeamMatchSettings) -> TeamMatcher<'b> {
        TeamMatcher::new(settings, self.identity.as_ref(), self.user_aliases, self.keywords)
    }

    fn candidates<'b>(&'b self, leagues: &'b [String]) -> Vec<Candidate<'b>> {
        let mut candidates = Vec::new();
        for league in leagues {
            if let Some(events) = self.events.get(league) {
                for event in events {
                    candidates.push(Candidate { league, event });
                }
            }
        }
        candidates
    }

    /// The zone a stream's written date and clock are in: the zone the name
    /// states, else the configured source timezone. `None` means unknown, which
    /// is not the user timezone — the stated-time gate only acts on a known zone.
    fn stream_timezone(&self, classified: &crate::matching::classifier::ClassifiedStream) -> Option<Tz> {
        super::stream_timezone(classified.normalized.extracted_tz.as_deref(), self.config.stream_tz)
    }

    /// Narrows a shortlist to the events sharing a word with the stream.
    ///
    /// The list is returned unchanged whenever the index cannot speak: the
    /// feature is off, the stream has no tokens, or the shortlist did not come
    /// from the indexed pool.
    fn narrowed_candidates<'c>(&self, tokens: &BTreeSet<String>, candidates: Vec<Candidate<'c>>) -> Vec<Candidate<'c>> {
        if !self.config.narrow_candidates || candidates.is_empty() || !self.team_index.covers(&candidates) {
            return candidates;
        }
        let Some(narrowed) = self.team_index.narrowed_keys(tokens) else { return candidates };
        // A shortlist with no member sharing a word would score nothing, and
        // an empty list would turn the index from a filter into the answer.
        if narrowed.is_empty() {
            return candidates;
        }
        candidates
            .into_iter()
            .filter(|candidate| narrowed.contains(&(candidate.league, candidate.event.id.as_str())))
            .collect()
    }

    fn fingerprint(&self, stream_id: i64, stream_name: &str) -> String {
        compute_fingerprint(self.config.group_id, stream_id, stream_name)
    }

    /// The event-card leagues among the searched leagues.
    fn event_card_leagues(&self) -> Vec<String> {
        self.config
            .search_leagues
            .iter()
            .filter(|league| league_event_type(league) == Some(EventType::EventCard))
            .cloned()
            .collect()
    }

    /// The racing leagues among the searched leagues.
    fn racing_leagues(&self) -> Vec<String> {
        self.config.search_leagues.iter().filter(|league| is_racing_league(league)).cloned().collect()
    }

    /// The tennis leagues among the searched leagues.
    fn tennis_leagues(&self) -> Vec<String> {
        self.config.search_leagues.iter().filter(|league| is_tennis_league(league)).cloned().collect()
    }

    fn classify_options(&self, target_date: NaiveDate) -> ClassifyOptions<'_> {
        classify_options_for(
            target_date,
            &self.config.search_leagues,
            self.keywords,
            self.custom_regex.as_ref(),
            &self.config.feed_home_terms,
            &self.config.feed_away_terms,
        )
    }

    fn apply_feed_side(&self, outcomes: &mut [MatchOutcome], classified: &ClassifiedStream) {
        for outcome in outcomes.iter_mut() {
            outcome.feed_side = outcome
                .event
                .as_ref()
                .and_then(|event| resolve_event_feed_side(classified, event, self.user_aliases))
                .or(classified.feed_hint);
        }
    }

    /// Matches one stream. A single-team stream can produce one outcome per
    /// event; every other category produces exactly one or a day-feed fan-out.
    pub fn match_stream(&mut self, stream_id: i64, stream_name: &str, target_date: NaiveDate) -> Vec<MatchOutcome> {
        self.match_stream_classified(stream_id, stream_name, target_date).0
    }

    /// Matches one stream and returns the classification it used, so a caller
    /// that reports on the stream never classifies it a second time.
    pub fn match_stream_classified(
        &mut self,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
    ) -> (Vec<MatchOutcome>, ClassifiedStream) {
        let classified = {
            let options = self.classify_options(target_date);
            classify_stream(stream_name, &options)
        };
        let fingerprint = self.fingerprint(stream_id, stream_name);
        if self.cache.is_user_skipped(&fingerprint) {
            let mut outcomes = vec![MatchOutcome::filtered(FilteredReason::UserSkipped)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("Skipped by user")];
            self.apply_feed_side(&mut outcomes, &classified);
            return (outcomes, classified);
        }

        if classified.category == StreamCategory::Placeholder {
            let mut outcomes = vec![MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("unclassifiable")];
            self.apply_feed_side(&mut outcomes, &classified);
            return (outcomes, classified);
        }
        if classified.category == StreamCategory::TeamOnly && !self.config.team_streams_enabled {
            let mut outcomes = vec![MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("team_streams_disabled")];
            self.apply_feed_side(&mut outcomes, &classified);
            return (outcomes, classified);
        }
        if !self.config.name_match_enabled
            && matches!(
                classified.category,
                StreamCategory::TeamVsTeam
                    | StreamCategory::TeamOnly
                    | StreamCategory::EventCard
                    | StreamCategory::RacingEvent
                    | StreamCategory::TennisMatch
                    | StreamCategory::AllStar
            )
        {
            let mut outcomes = vec![MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("name_match_disabled")];
            self.apply_feed_side(&mut outcomes, &classified);
            return (outcomes, classified);
        }

        if self.config.negative_cache_enabled {
            if let Some(replayed) = self.replayed_failure(&fingerprint, stream_name, stream_id, target_date) {
                let mut outcomes = vec![replayed];
                self.apply_feed_side(&mut outcomes, &classified);
                return (outcomes, classified);
            }
        }

        if matches!(
            classified.category,
            StreamCategory::EventCard
                | StreamCategory::RacingEvent
                | StreamCategory::TennisMatch
                | StreamCategory::AllStar
        ) {
            if let Some(cached) = self.cached_match(&fingerprint, &classified, target_date, stream_id, stream_name) {
                let mut outcomes = vec![cached];
                self.apply_feed_side(&mut outcomes, &classified);
                return (outcomes, classified);
            }
        }

        let mut outcomes = match classified.category {
            StreamCategory::TeamVsTeam => {
                self.match_team_vs_team(&fingerprint, stream_id, stream_name, target_date, &classified)
            }
            StreamCategory::TeamOnly => self.match_team_only(stream_id, stream_name, target_date, &classified),
            StreamCategory::EventCard => {
                self.match_event_card_stream(&fingerprint, stream_id, stream_name, target_date, &classified)
            }
            StreamCategory::RacingEvent => {
                self.match_racing_stream(&fingerprint, stream_id, stream_name, target_date, &classified)
            }
            StreamCategory::TennisMatch => {
                self.match_tennis_stream(&fingerprint, stream_id, stream_name, target_date, &classified)
            }
            StreamCategory::AllStar => self.match_all_star_stream(target_date, &classified),
            StreamCategory::Placeholder => vec![MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)],
        };

        self.remember(&fingerprint, &outcomes, target_date);
        self.apply_feed_side(&mut outcomes, &classified);
        for outcome in &mut outcomes {
            if outcome.stream_name.is_none() {
                outcome.stream_name = Some(stream_name.to_string());
            }
            if outcome.stream_id.is_none() {
                outcome.stream_id = Some(stream_id);
            }
        }
        (outcomes, classified)
    }

    fn match_team_vs_team(
        &mut self,
        fingerprint: &str,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        if let Some(cached) = self.cached_match(fingerprint, classified, target_date, stream_id, stream_name) {
            return vec![cached];
        }
        let search_leagues: Vec<String> =
            self.config.search_leagues.iter().filter(|league| !is_tennis_league(league)).cloned().collect();
        if search_leagues.is_empty() {
            return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("No non-tennis leagues configured for team matching")];
        }
        let settings = self.team_settings();
        let matcher = self.team_matcher(&settings);
        let candidates = self.candidates(&search_leagues);
        let tokens = matcher.candidate_tokens(classified.team1.as_deref(), classified.team2.as_deref());
        let candidates = self.narrowed_candidates(&tokens, candidates);
        let mut ctx = TeamMatchContext {
            stream_name: stream_name.to_string(),
            stream_id,
            target_date,
            classified,
            team1: classified.team1.clone(),
            team2: classified.team2.clone(),
            user_tz: self.config.user_tz,
            stream_tz: self.stream_timezone(classified),
            anchor_unix: None,
        };
        let outcome = if search_leagues.len() == 1 {
            matcher.match_single_league(&mut ctx, &search_leagues[0], &candidates)
        } else {
            matcher.match_multi_league(&mut ctx, &search_leagues, &candidates)
        };
        drop(candidates);
        drop(matcher);
        if let (true, Some(event)) = (outcome.is_matched(), outcome.event.clone()) {
            let league = outcome.detected_league.clone().unwrap_or_else(|| event.league.clone());
            if let Some(method) = outcome.match_method {
                self.cache.set_match(fingerprint, &event, &league, method, self.config.generation);
            }
        }
        vec![outcome]
    }

    fn match_team_only(
        &mut self,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        let leagues: Vec<String> = self
            .config
            .include_leagues
            .clone()
            .map_or_else(|| self.config.search_leagues.clone(), |leagues| leagues.into_iter().collect());
        let leagues: Vec<String> = leagues.into_iter().filter(|league| !is_tennis_league(league)).collect();
        let settings = self.team_settings();
        let matcher = self.team_matcher(&settings);
        let candidates = self.candidates(&leagues);
        let tokens = matcher.candidate_tokens(classified.team1.as_deref(), None);
        let candidates = self.narrowed_candidates(&tokens, candidates);
        let mut ctx = TeamMatchContext {
            stream_name: stream_name.to_string(),
            stream_id,
            target_date,
            classified,
            team1: classified.team1.clone(),
            team2: classified.team2.clone(),
            user_tz: self.config.user_tz,
            stream_tz: self.stream_timezone(classified),
            anchor_unix: None,
        };
        matcher.match_team_only(&mut ctx, &leagues, &candidates)
    }

    fn match_event_card_stream(
        &mut self,
        fingerprint: &str,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        let leagues = self.event_card_leagues();
        if leagues.is_empty() {
            return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("No event card leagues configured")];
        }
        let mut last: Option<MatchOutcome> = None;
        for league in &leagues {
            let event_refs: Vec<&Event> =
                self.events.get(league).map(|events| events.iter().collect()).unwrap_or_default();
            let outcome = match_event_card(classified, league, target_date, &event_refs, self.config.user_tz);
            drop(event_refs);
            if outcome.is_matched() {
                if let (Some(event), Some(method)) = (outcome.event.as_ref(), outcome.match_method) {
                    self.cache.set_match(fingerprint, event, league, method, self.config.generation);
                }
                return vec![outcome];
            }
            last = Some(outcome);
        }
        let mut failed = last.unwrap_or_else(|| MatchOutcome::failed(FailedReason::NoEventCardMatch));
        failed.detail = Some("No matching event card found".to_string());
        vec![failed]
    }

    fn match_racing_stream(
        &mut self,
        fingerprint: &str,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        let mut leagues = self.racing_leagues();
        if leagues.is_empty() {
            return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("No racing leagues configured")];
        }
        let original = &classified.normalized.original;
        if let Some(named) = crate::matching::classifier::detect_racing_series_leagues(original) {
            let scoped: Vec<String> = leagues.iter().filter(|league| named.contains(league)).cloned().collect();
            if scoped.is_empty() {
                return vec![MatchOutcome::failed(FailedReason::NoRacingMatch)
                    .with_stream_name(stream_name)
                    .with_stream_id(stream_id)
                    .with_detail(&format!(
                        "Stream names a racing series with no configured league ({})",
                        named.join(", ")
                    ))];
            }
            leagues = scoped;
        }
        let nascar_named = crate::matching::classifier::detect_nascar_series(original);
        if nascar_named.len() == 1 {
            leagues.retain(|league| {
                !crate::matching::racing_matcher::NASCAR_SERIES_WORDS.contains(&league.as_str())
                    || nascar_named.iter().any(|named| named == league)
            });
        }
        leagues.sort();

        let mut time_only: Option<MatchOutcome> = None;
        let mut last: Option<MatchOutcome> = None;
        for league in leagues {
            let event_refs: Vec<&Event> =
                self.events.get(&league).map(|events| events.iter().collect()).unwrap_or_default();
            let outcome = match_racing(
                classified,
                &league,
                target_date,
                &event_refs,
                &crate::matching::racing_matcher::RacingMatchOptions {
                    user_tz: self.config.user_tz,
                    stream_tz: self.config.stream_tz,
                    anchor_unix: None,
                    sport_durations: &self.config.sport_durations,
                    settings: &self.config.racing,
                },
            );
            drop(event_refs);
            if outcome.is_matched() {
                if time_only.is_none() || !outcome.time_only {
                    if let (Some(event), Some(method)) = (outcome.event.as_ref(), outcome.match_method) {
                        self.cache.set_match(fingerprint, event, &league, method, self.config.generation);
                    }
                }
                if !outcome.time_only {
                    return vec![outcome];
                }
                if time_only.is_none() {
                    time_only = Some(outcome);
                }
            } else {
                last = Some(outcome);
            }
        }
        if let Some(outcome) = time_only {
            return vec![outcome];
        }
        let mut failed = last.unwrap_or_else(|| MatchOutcome::failed(FailedReason::NoRacingMatch));
        failed.detail = Some("No matching racing event found".to_string());
        vec![failed]
    }

    fn match_tennis_stream(
        &mut self,
        fingerprint: &str,
        stream_id: i64,
        stream_name: &str,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        let leagues = self.tennis_leagues();
        if leagues.is_empty() {
            return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detail("No tennis leagues configured")];
        }
        if classified.team1.is_none() || classified.team2.is_none() {
            return match_feed(
                classified,
                &leagues,
                target_date,
                &self.events,
                self.config.user_tz,
                &self.config.tennis,
            );
        }
        let mut last: Option<MatchOutcome> = None;
        for league in &leagues {
            let Some(event_pool) = self.events.get(league) else { continue };
            let outcome =
                match_tennis(classified, league, target_date, event_pool, self.config.user_tz, &self.config.tennis);
            if outcome.is_matched() {
                if let (Some(event), Some(method)) = (outcome.event.as_ref(), outcome.match_method) {
                    self.cache.set_match(fingerprint, event, league, method, self.config.generation);
                }
                return vec![outcome];
            }
            last = Some(outcome);
        }
        last.map_or_else(|| vec![MatchOutcome::failed(FailedReason::NoTennisMatch)], |outcome| vec![outcome])
    }

    fn match_all_star_stream(
        &self,
        target_date: NaiveDate,
        classified: &crate::matching::classifier::ClassifiedStream,
    ) -> Vec<MatchOutcome> {
        let enabled: Vec<String> = self
            .config
            .include_leagues
            .clone()
            .map_or_else(|| self.config.search_leagues.clone(), |leagues| leagues.into_iter().collect());
        let enabled: Vec<String> = enabled.into_iter().filter(|league| !is_tennis_league(league)).collect();
        match_all_star(classified, &enabled, target_date, &self.events, self.config.user_tz, None)
    }

    fn cached_match(
        &mut self,
        fingerprint: &str,
        classified: &crate::matching::classifier::ClassifiedStream,
        target_date: NaiveDate,
        stream_id: i64,
        stream_name: &str,
    ) -> Option<MatchOutcome> {
        let entry = self.cache.get(fingerprint)?.clone();
        // A failure and a skip carry no event to replay.
        if entry.event_id == FAILED_MATCH_EVENT_ID || entry.event_id == USER_SKIPPED_EVENT_ID {
            return None;
        }
        // A verdict for a league this source no longer searches describes another
        // configuration: drop it before the day shortcut can accept it.
        if !self.searches_league(&entry.league) {
            self.cache.delete(fingerprint);
            return None;
        }

        if entry.user_corrected {
            let event =
                entry.pinned_event.as_deref().cloned().or_else(|| self.listed_event(&entry.league, &entry.event_id))?;
            self.cache.touch(fingerprint, self.config.generation);
            let outcome = MatchOutcome::matched(MatchMethod::UserCorrected, event)
                .with_stream_name(stream_name)
                .with_stream_id(stream_id)
                .with_detected_league(&entry.league)
                .with_parsed_sides(
                    classified.team1.as_deref().unwrap_or(""),
                    classified.team2.as_deref().unwrap_or(""),
                );
            return Some(outcome);
        }

        // The event comes from the current pool: a verdict whose event is gone is a
        // miss, and one made for another kickoff or session set is dropped.
        let Some(event) = self.listed_event(&entry.league, &entry.event_id) else {
            self.cache.delete(fingerprint);
            return None;
        };
        let session_starts: Vec<i64> = event.sessions.iter().map(|session| session.start_unix).collect();
        if entry.event_start_unix.is_some_and(|start| start != event.start_unix)
            || session_starts != entry.session_start_unix
        {
            self.cache.delete(fingerprint);
            return None;
        }

        let event_date = crate::time::local_date(&self.config.user_tz, event.start_unix);
        let session_dates: Vec<NaiveDate> = event
            .sessions
            .iter()
            .filter_map(|session| crate::time::local_date(&self.config.user_tz, session.start_unix))
            .collect();
        let active_today = event_date == Some(target_date) || session_dates.contains(&target_date);
        let latest_event_date = event_date.into_iter().chain(session_dates).max()?;
        if latest_event_date < target_date {
            return None;
        }
        if !active_today {
            let extracted_date =
                classified.normalized.extracted_date.filter(|_| classified.normalized.extracted_date_trusted)?;
            let listed = &event;
            let compare_tz =
                super::stream_timezone(classified.normalized.extracted_tz.as_deref(), self.config.stream_tz)
                    .unwrap_or(self.config.user_tz);
            let mut listed_dates: Vec<NaiveDate> = Vec::new();
            if let Some(day) = crate::time::local_date(&compare_tz, listed.start_unix) {
                listed_dates.push(day);
            }
            for session in &listed.sessions {
                if let Some(day) = crate::time::local_date(&compare_tz, session.start_unix) {
                    listed_dates.push(day);
                }
            }
            if !listed_dates.contains(&extracted_date) {
                return None;
            }
        }
        self.cache.touch(fingerprint, self.config.generation);
        let mut outcome = MatchOutcome::matched(MatchMethod::Cache, event)
            .with_stream_name(stream_name)
            .with_stream_id(stream_id)
            .with_detected_league(&entry.league)
            .with_parsed_sides(classified.team1.as_deref().unwrap_or(""), classified.team2.as_deref().unwrap_or(""));
        outcome.origin_match_method = entry.match_method.clone();
        Some(outcome)
    }

    /// Whether this source searches `league`: it must be in the search list and,
    /// when the group subscribes to a narrower set, in that set too.
    fn searches_league(&self, league: &str) -> bool {
        let searched = self.config.search_leagues.iter().any(|code| code.eq_ignore_ascii_case(league));
        let included = self
            .config
            .include_leagues
            .as_ref()
            .is_none_or(|included| included.iter().any(|code| code.eq_ignore_ascii_case(league)));
        searched && included
    }

    /// The pool's event with `event_id` in `league`.
    fn listed_event(&self, league: &str, event_id: &str) -> Option<Event> {
        if !self.searches_league(league) {
            return None;
        }
        self.events.get(league)?.iter().find(|event| event.id == event_id).cloned()
    }

    fn replayed_failure(
        &mut self,
        fingerprint: &str,
        stream_name: &str,
        stream_id: i64,
        target_date: NaiveDate,
    ) -> Option<MatchOutcome> {
        let entry = self.cache.get(fingerprint)?.clone();
        if entry.event_id != FAILED_MATCH_EVENT_ID {
            return None;
        }
        let reason = entry
            .failed_reason
            .as_deref()
            .and_then(failed_reason_from_str)
            .filter(|reason| is_cacheable_failure(*reason))?;
        // A failure remembered against other schedule data is not evidence
        // about this pool: drop it and score the stream again.
        if entry.data_fingerprint.as_deref() != Some(self.config.data_fingerprint.as_str()) {
            self.cache.delete(fingerprint);
            return None;
        }
        let target_key = target_date.to_string();
        if reason == FailedReason::NoEventFound && entry.target_date.as_deref() != Some(target_key.as_str()) {
            self.cache.delete(fingerprint);
            return None;
        }
        self.cache.touch(fingerprint, self.config.generation);
        let mut outcome = MatchOutcome::failed(reason).with_stream_name(stream_name).with_stream_id(stream_id);
        outcome.detail = Some("replayed from the negative cache".to_string());
        outcome.origin_match_method = entry.match_method.clone();
        Some(outcome)
    }

    fn remember(&mut self, fingerprint: &str, outcomes: &[MatchOutcome], target_date: NaiveDate) {
        if !self.config.negative_cache_enabled || outcomes.is_empty() {
            return;
        }
        if outcomes.iter().any(|outcome| outcome.category != ResultCategory::Failed) {
            return;
        }
        let reasons: BTreeSet<FailedReason> = outcomes.iter().filter_map(|outcome| outcome.failed_reason).collect();
        if reasons.len() != 1 {
            return;
        }
        let Some(reason) = reasons.into_iter().next() else { return };
        if !is_cacheable_failure(reason) {
            return;
        }
        let target = (reason == FailedReason::NoEventFound).then_some(target_date);
        self.cache.set_failed(fingerprint, reason, target, self.config.generation, &self.config.data_fingerprint);
    }

    /// Matches many streams, in input order.
    pub fn match_streams(
        &mut self,
        streams: &[(i64, String)],
        target_date: NaiveDate,
    ) -> Vec<(i64, Vec<MatchOutcome>)> {
        streams.iter().map(|(stream_id, name)| (*stream_id, self.match_stream(*stream_id, name, target_date))).collect()
    }
}

fn league_event_type(league: &str) -> Option<EventType> { crate::leagues::get(league).map(|row| row.event_type) }

fn league_sport(league: &str) -> Option<&'static str> { crate::leagues::get(league).map(|row| row.sport.as_str()) }

fn is_tennis_league(league: &str) -> bool {
    league_sport(league) == Some("tennis")
        || league.contains("tennis")
        || league.starts_with("atp.")
        || league.starts_with("wta.")
}

/// Whether the league is raced: an event-typed league whose sport is racing.
/// A code the built-in table does not know keeps the legacy racing behavior.
fn is_racing_league(league: &str) -> bool {
    match crate::leagues::get(league) {
        Some(row) => row.event_type == EventType::Event && row.sport == "racing",
        None => !is_tennis_league(league),
    }
}

fn failed_reason_from_str(value: &str) -> Option<FailedReason> {
    [
        FailedReason::TeamsNotParsed,
        FailedReason::Team1NotFound,
        FailedReason::Team2NotFound,
        FailedReason::BothTeamsNotFound,
        FailedReason::NoCommonLeague,
        FailedReason::FixtureNotInLeague,
        FailedReason::FixtureLeagueNotSubscribed,
        FailedReason::NoLeagueDetected,
        FailedReason::AmbiguousLeague,
        FailedReason::NoEventFound,
        FailedReason::CandidatesGated,
        FailedReason::EventBeyondWindow,
        FailedReason::NoEventCardMatch,
        FailedReason::NoRacingMatch,
        FailedReason::NoTennisMatch,
        FailedReason::TennisTournamentMismatch,
        FailedReason::TennisMatchupUnknown,
        FailedReason::NoEpgProgramMatch,
        FailedReason::NoEpgChannel,
        FailedReason::EpgUnavailable,
        FailedReason::DateMismatch,
    ]
    .into_iter()
    .find(|reason| reason.as_str() == value)
}

fn taught_teams<'e>(events: impl Iterator<Item = &'e Event>) -> Vec<TaughtTeam> {
    let mut teams: BTreeSet<(String, String, String, String, String, String)> = BTreeSet::new();
    for event in events {
        if event.sport.trim().to_lowercase() == "tennis" {
            continue;
        }
        for team in [&event.home, &event.away] {
            if team.name.trim().is_empty() || team.id.starts_with('-') || team.name.trim().eq_ignore_ascii_case("tbd") {
                continue;
            }
            teams.insert((
                team.name.clone(),
                team.short_name.clone(),
                team.abbreviation.clone(),
                team.location.clone().unwrap_or_default(),
                event.league.clone(),
                if team.sport.is_empty() { event.sport.clone() } else { team.sport.clone() },
            ));
        }
    }
    teams
        .into_iter()
        .map(|(name, short_name, abbreviation, location, league, sport)| TaughtTeam {
            name,
            short_name: (!short_name.is_empty()).then_some(short_name),
            abbreviation: (!abbreviation.is_empty()).then_some(abbreviation),
            location: (!location.is_empty()).then_some(location),
            league,
            sport,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        matching::{
            classifier::ClassifiedStream, detection::DetectionKeywords, normalizer::NormalizedStream,
            result::MatchMethod,
        },
        model::{Status, Team},
    };

    fn day(text: &str) -> NaiveDate { NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("a valid test date") }

    fn event(start_unix: i64) -> Event {
        Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            start_unix,
            home: Team { id: "12".to_string(), name: "Chiefs".to_string(), ..Team::default() },
            away: Team { id: "8".to_string(), name: "Lions".to_string(), ..Team::default() },
            status: Status::default(),
            ..Event::default()
        }
    }

    fn cached_stream(extracted_date: NaiveDate, extracted_tz: &str) -> ClassifiedStream {
        ClassifiedStream {
            category: StreamCategory::TeamVsTeam,
            normalized: NormalizedStream {
                original: "NFL Detroit Lions at Kansas City Chiefs 03/15 22:00 ET".to_string(),
                normalized: "detroit lions kansas city chiefs".to_string(),
                extracted_date: Some(extracted_date),
                extracted_date_trusted: true,
                extracted_time: chrono::NaiveTime::from_hms_opt(22, 0, 0),
                extracted_tz: Some(extracted_tz.to_string()),
                provider_prefix: None,
            },
            team1: Some("Detroit Lions".to_string()),
            team2: Some("Kansas City Chiefs".to_string()),
            separator_found: None,
            event_hint: None,
            card_segment: None,
            league_hint: None,
            sport_hint: None,
            custom_regex_used: false,
            feed_hint: None,
            feed_team_hint: None,
            feed_text: String::new(),
            matchup_split: None,
        }
    }

    fn replay_matcher(stream_tz: Option<Tz>, pool: Event, cached: Event) -> StreamMatcher<'static> {
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &cached, "nfl", MatchMethod::Fuzzy, 1);
        let config = MatcherConfig {
            search_leagues: vec!["nfl".to_string()],
            user_tz: chrono_tz::UTC,
            stream_tz,
            ..MatcherConfig::default()
        };
        let events = BTreeMap::from([("nfl".to_string(), vec![pool])]);
        StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), events, cache)
    }

    #[test]
    fn the_positive_cache_stores_a_verdict_not_the_event() {
        let kickoff = 1_773_630_000;
        let mut stored = event(kickoff);
        stored.name = "Detroit Lions at Kansas City Chiefs".to_string();
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &stored, "nfl", MatchMethod::Fuzzy, 1);

        let json = serde_json::to_string(&cache).expect("the cache serializes");
        assert!(!json.contains("Chiefs"), "the event itself is not stored: {json}");
        assert!(json.contains("\"event_id\":\"evt-1\""), "{json}");
        assert!(json.len() < 400, "a verdict stays small, got {} bytes: {json}", json.len());
    }

    #[test]
    fn a_replayed_match_carries_the_current_pool_event() {
        let kickoff = 1_773_630_000;
        let cached = event(kickoff);
        let mut pool = event(kickoff);
        pool.name = "Detroit Lions at Kansas City Chiefs (moved venue)".to_string();
        let mut matcher = replay_matcher(None, pool, cached);

        let stream = cached_stream(day("2026-03-15"), "America/New_York");
        let replayed = matcher
            .cached_match("fp", &stream, day("2026-03-15"), 1, "NFL 03/15 22:00 ET")
            .expect("the verdict replays");
        assert_eq!(
            replayed.event.map(|event| event.name),
            Some("Detroit Lions at Kansas City Chiefs (moved venue)".to_string()),
            "the pool's event is returned, not a stored copy"
        );
    }

    #[test]
    fn a_moved_kickoff_drops_the_cached_verdict() {
        let cached = event(1_773_630_000);
        let moved = event(1_773_633_600);
        let mut matcher = replay_matcher(None, moved, cached);

        let stream = cached_stream(day("2026-03-15"), "America/New_York");
        assert!(matcher.cached_match("fp", &stream, day("2026-03-15"), 1, "NFL").is_none());
        assert!(matcher.cache().get("fp").is_none(), "a verdict made for another kickoff is dropped");
    }

    #[test]
    fn a_verdict_for_a_league_no_longer_searched_is_dropped_before_the_day_shortcut() {
        let kickoff = 1_773_630_000;
        let pool = event(kickoff);
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &pool, "nba", MatchMethod::Fuzzy, 1);
        let config = MatcherConfig {
            search_leagues: vec!["nfl".to_string()],
            user_tz: chrono_tz::UTC,
            ..MatcherConfig::default()
        };
        let events = BTreeMap::from([("nfl".to_string(), vec![pool.clone()]), ("nba".to_string(), vec![pool])]);
        let mut matcher = StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), events, cache);

        let stream = cached_stream(day("2026-03-15"), "America/New_York");
        // The event is active today, so only the league gate can reject it.
        assert!(matcher.cached_match("fp", &stream, day("2026-03-15"), 1, "NFL").is_none());
        assert!(matcher.cache().get("fp").is_none(), "the stale league's verdict is deleted");
    }

    #[test]
    fn a_verdict_outside_the_include_set_is_dropped() {
        let kickoff = 1_773_630_000;
        let pool = event(kickoff);
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &pool, "nfl", MatchMethod::Fuzzy, 1);
        let config = MatcherConfig {
            search_leagues: vec!["nfl".to_string(), "nba".to_string()],
            include_leagues: Some(BTreeSet::from(["nba".to_string()])),
            user_tz: chrono_tz::UTC,
            ..MatcherConfig::default()
        };
        let events = BTreeMap::from([("nfl".to_string(), vec![pool.clone()])]);
        let mut matcher = StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), events, cache);

        let stream = cached_stream(day("2026-03-15"), "America/New_York");
        assert!(matcher.cached_match("fp", &stream, day("2026-03-15"), 1, "NFL").is_none());
        assert!(matcher.cache().get("fp").is_none());
    }

    #[test]
    fn the_cached_date_check_reads_the_streams_own_zone() {
        // Kickoff 2026-03-15 23:00 in New York is 2026-03-16 03:00Z.
        let kickoff = 1_773_630_000; // 2026-03-16T03:00:00Z
        let pool = event(kickoff);
        let cached = event(kickoff);
        // The configured source zone says Tokyo; the name says New York. Only the
        // name's zone puts the event on the 15th the stream states.
        let mut matcher = replay_matcher(Some("Asia/Tokyo".parse().expect("a valid zone")), pool, cached);

        let stream = cached_stream(day("2026-03-15"), "America/New_York");
        let replayed = matcher.cached_match("fp", &stream, day("2026-03-15"), 1, "NFL 03/15 22:00 ET");
        assert!(replayed.is_some(), "the name's zone dates the event on the day the stream states");
        assert_eq!(replayed.and_then(|outcome| outcome.event).map(|event| event.id), Some("evt-1".to_string()));
    }
}
