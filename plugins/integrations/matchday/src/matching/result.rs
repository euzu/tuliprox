//! Match outcomes and the reasons a stream did or did not become a channel.
//!
//! Four discrete categories keep the report honest:
//!
//! * [`ResultCategory::Filtered`] — the stream was never matched (configuration
//!   or a pre-match eligibility rule).
//! * [`ResultCategory::Failed`] — matching was attempted and came up short.
//! * [`ResultCategory::Matched`] — an event was found.
//! * [`ResultCategory::Excluded`] — an event was found, but lifecycle timing or
//!   configuration keeps the channel away.
//!
//! Only the first two are failures or exclusions the user did not ask for;
//! a filtered stream is an expected exclusion and does not count against the
//! match rate.

use crate::{matching::classifier::FeedSide, model::Event};
use std::collections::BTreeMap;

/// The top-level category of a match result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResultCategory {
    Filtered,
    Failed,
    Matched,
    Excluded,
}

impl ResultCategory {
    /// The category's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            ResultCategory::Filtered => "filtered",
            ResultCategory::Failed => "failed",
            ResultCategory::Matched => "matched",
            ResultCategory::Excluded => "excluded",
        }
    }
}

/// Why a stream was filtered before matching was attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FilteredReason {
    /// No matchup, date or event pattern: not an event stream.
    NotEvent,
    /// Did not match the user's inclusion pattern.
    IncludeRegex,
    /// Matched the user's exclusion pattern.
    ExcludeRegex,
    /// The detected league is not one the group searches.
    LeagueNotIncluded,
    /// The stream is no longer in the source playlist.
    Stale,
    /// The detected sport is not supported.
    SportNotSupported,
    /// The user chose "skip stream" for this stream.
    UserSkipped,
}

impl FilteredReason {
    /// The reason's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            FilteredReason::NotEvent => "not_event",
            FilteredReason::IncludeRegex => "include_regex",
            FilteredReason::ExcludeRegex => "exclude_regex",
            FilteredReason::LeagueNotIncluded => "league_not_included",
            FilteredReason::Stale => "stale",
            FilteredReason::SportNotSupported => "sport_not_supported",
            FilteredReason::UserSkipped => "user_skipped",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(&self) -> &'static str {
        match self {
            FilteredReason::NotEvent => "Not an event stream",
            FilteredReason::IncludeRegex => "Didn't match include regex",
            FilteredReason::ExcludeRegex => "Matched exclude regex",
            FilteredReason::LeagueNotIncluded => "League not in group",
            FilteredReason::Stale => "Stale stream",
            FilteredReason::SportNotSupported => "Sport not supported",
            FilteredReason::UserSkipped => "Skipped by user",
        }
    }
}

/// Why matching was attempted but could not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailedReason {
    /// No team names could be extracted from the stream.
    TeamsNotParsed,
    /// The first side is not a team the provider knows.
    Team1NotFound,
    /// The second side is not a team the provider knows.
    Team2NotFound,
    /// Neither side is a team the provider knows.
    BothTeamsNotFound,
    /// Both sides are teams, but in leagues that never meet.
    NoCommonLeague,
    /// Both sides are real teams, and the league being matched is not one where
    /// they could meet (an NHL stream offered to an MLB source).
    FixtureNotInLeague,
    /// The fixture could exist, but every league it could be in is outside the
    /// install's subscription, so no events were ever fetched.
    FixtureLeagueNotSubscribed,
    /// The teams matched but the league cannot be determined.
    NoLeagueDetected,
    /// Several leagues are possible and none can be chosen.
    AmbiguousLeague,
    /// The teams matched and the league is known; no game is scheduled.
    NoEventFound,
    /// Candidates existed but were all skipped before scoring (window, anchor
    /// tolerance, sport hint), so nothing was compared.
    CandidatesGated,
    /// The stream's own trusted date sits beyond the fetch window; it will
    /// match once the event enters the window.
    EventBeyondWindow,
    /// No card matched an event-card stream.
    NoEventCardMatch,
    /// No race weekend matched a racing stream.
    NoRacingMatch,
    /// No match matched a tennis stream.
    NoTennisMatch,
    /// Both players resolved, but the stream names a different tournament.
    TennisTournamentMismatch,
    /// A tennis programme names no tournament and neither a player pair nor a
    /// court, so the matchup cannot be known.
    TennisMatchupUnknown,
    /// The guide had programmes in the window and none bound to an event.
    NoEpgProgramMatch,
    /// No guide could be found for the stream at all.
    NoEpgChannel,
    /// The guide could not be read this run.
    EpgUnavailable,
    /// The stream's date does not match any candidate's date.
    DateMismatch,
    /// The user's correction that pinned the stream was removed; the next pass
    /// matches it again. Never produced by the matcher.
    CorrectionRemoved,
}

impl FailedReason {
    /// The reason's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            FailedReason::TeamsNotParsed => "teams_not_parsed",
            FailedReason::Team1NotFound => "team1_not_found",
            FailedReason::Team2NotFound => "team2_not_found",
            FailedReason::BothTeamsNotFound => "both_teams_not_found",
            FailedReason::NoCommonLeague => "no_common_league",
            FailedReason::FixtureNotInLeague => "fixture_not_in_league",
            FailedReason::FixtureLeagueNotSubscribed => "fixture_league_not_subscribed",
            FailedReason::NoLeagueDetected => "no_league_detected",
            FailedReason::AmbiguousLeague => "ambiguous_league",
            FailedReason::NoEventFound => "no_event_found",
            FailedReason::CandidatesGated => "candidates_gated",
            FailedReason::EventBeyondWindow => "event_beyond_window",
            FailedReason::NoEventCardMatch => "no_event_card_match",
            FailedReason::NoRacingMatch => "no_racing_match",
            FailedReason::NoTennisMatch => "no_tennis_match",
            FailedReason::TennisTournamentMismatch => "tennis_tournament_mismatch",
            FailedReason::TennisMatchupUnknown => "tennis_matchup_unknown",
            FailedReason::NoEpgProgramMatch => "no_epg_program_match",
            FailedReason::NoEpgChannel => "no_epg_channel",
            FailedReason::EpgUnavailable => "epg_unavailable",
            FailedReason::DateMismatch => "date_mismatch",
            FailedReason::CorrectionRemoved => "correction_removed",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(&self) -> &'static str {
        match self {
            FailedReason::TeamsNotParsed => "Could not parse team names",
            FailedReason::Team1NotFound => "First team not found",
            FailedReason::Team2NotFound => "Second team not found",
            FailedReason::BothTeamsNotFound => "Neither team found",
            FailedReason::NoCommonLeague => "Teams have no common league",
            FailedReason::FixtureNotInLeague => "Fixture is not in this league",
            FailedReason::FixtureLeagueNotSubscribed => "Fixture league is not subscribed",
            FailedReason::NoLeagueDetected => "Could not detect league",
            FailedReason::AmbiguousLeague => "Multiple leagues possible",
            FailedReason::NoEventFound => "No scheduled event found",
            FailedReason::CandidatesGated => "All candidates were skipped",
            FailedReason::EventBeyondWindow => "Event is beyond the fetch window",
            FailedReason::NoEventCardMatch => "No matching event card",
            FailedReason::NoRacingMatch => "No matching racing event",
            FailedReason::NoTennisMatch => "No matching tennis match",
            FailedReason::TennisTournamentMismatch => "Stream names a different tournament",
            FailedReason::TennisMatchupUnknown => "Tennis matchup not known",
            FailedReason::NoEpgProgramMatch => "No guide programme matched",
            FailedReason::NoEpgChannel => "No guide found for this stream",
            FailedReason::EpgUnavailable => "Guide could not be read",
            FailedReason::DateMismatch => "Stream date doesn't match event",
            FailedReason::CorrectionRemoved => "The correction was removed",
        }
    }
}

/// How a successful match was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchMethod {
    /// A cached algorithmic match.
    Cache,
    /// The user corrected (pinned) the match.
    UserCorrected,
    /// A user-defined alias.
    Alias,
    /// A team-name pattern taken from the events.
    Pattern,
    /// Fuzzy string matching.
    Fuzzy,
    /// A keyword match (event cards).
    Keyword,
    /// The group has a single assigned league.
    Direct,
    /// A guide programme matched.
    Epg,
}

impl MatchMethod {
    /// The method's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchMethod::Cache => "cache",
            MatchMethod::UserCorrected => "user_corrected",
            MatchMethod::Alias => "alias",
            MatchMethod::Pattern => "pattern",
            MatchMethod::Fuzzy => "fuzzy",
            MatchMethod::Keyword => "keyword",
            MatchMethod::Direct => "direct",
            MatchMethod::Epg => "epg",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(&self) -> &'static str {
        match self {
            MatchMethod::Cache => "Cache hit",
            MatchMethod::UserCorrected => "User corrected",
            MatchMethod::Alias => "Alias match",
            MatchMethod::Pattern => "Pattern match",
            MatchMethod::Fuzzy => "Fuzzy match",
            MatchMethod::Keyword => "Keyword match",
            MatchMethod::Direct => "Direct assignment",
            MatchMethod::Epg => "Guide match",
        }
    }
}

/// Why a matched stream is nonetheless excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExcludedReason {
    /// The match is in a league the group does not include.
    LeagueNotIncluded,
    /// The event is final.
    EventFinal,
    /// The event ended past the delete threshold.
    EventPast,
    /// Too early to create the channel.
    BeforeWindow,
    /// The event is postponed and postponed channels are off.
    EventPostponed,
    /// No event template covers the league or sport.
    NoEventTemplate,
}

impl ExcludedReason {
    /// The reason's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            ExcludedReason::LeagueNotIncluded => "league_not_included",
            ExcludedReason::EventFinal => "event_final",
            ExcludedReason::EventPast => "event_past",
            ExcludedReason::BeforeWindow => "before_window",
            ExcludedReason::EventPostponed => "event_postponed",
            ExcludedReason::NoEventTemplate => "no_event_template",
        }
    }

    /// The human-readable description.
    #[must_use]
    pub fn display(&self) -> &'static str {
        match self {
            ExcludedReason::LeagueNotIncluded => "League not in group",
            ExcludedReason::EventFinal => "Event is final",
            ExcludedReason::EventPast => "Event already ended",
            ExcludedReason::BeforeWindow => "Before create window",
            ExcludedReason::EventPostponed => "Event is postponed",
            ExcludedReason::NoEventTemplate => "No event template for this league",
        }
    }
}

/// Which reason an outcome carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Filtered(FilteredReason),
    Failed(FailedReason),
    Excluded(ExcludedReason),
}

impl Reason {
    /// The reason's stored name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Reason::Filtered(reason) => reason.as_str(),
            Reason::Failed(reason) => reason.as_str(),
            Reason::Excluded(reason) => reason.as_str(),
        }
    }
}

/// The unified result of matching one stream.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchOutcome {
    pub category: ResultCategory,
    /// Set for a filtered outcome.
    pub filtered_reason: Option<FilteredReason>,
    /// Set for a failed outcome.
    pub failed_reason: Option<FailedReason>,
    /// Set for an excluded outcome.
    pub excluded_reason: Option<ExcludedReason>,
    /// How the event was matched, for matched and excluded outcomes.
    pub match_method: Option<MatchMethod>,
    /// The matched event.
    pub event: Option<Event>,
    /// The league the match resolved to.
    pub detected_league: Option<String>,
    /// Match confidence, 0.0 to 1.0.
    pub confidence: f64,
    /// For a cache hit: the method the cached entry was made with.
    pub origin_match_method: Option<String>,
    /// For a guide match: the programme's broadcast start, unix seconds.
    pub epg_program_start: Option<i64>,
    /// For a guide match: the programme's broadcast end, unix seconds.
    pub epg_program_end: Option<i64>,
    /// For a guide match: the programme's cleaned title and subtitle.
    pub epg_program_title: Option<String>,
    /// The stream's own name.
    pub stream_name: Option<String>,
    /// The stream's id in the source.
    pub stream_id: Option<i64>,
    /// A failure detail for triage.
    pub detail: Option<String>,
    /// The first parsed side, for display and debugging.
    pub parsed_team1: Option<String>,
    /// The second parsed side.
    pub parsed_team2: Option<String>,
    /// For a team-only match: which event side the team is.
    pub matched_side: Option<String>,
    /// Racing only: the match rests on the timestamp landing in a session.
    pub time_only: bool,
    /// For a league-not-included exclusion: the league that was found.
    pub found_league: Option<String>,
    /// For a league-not-included exclusion: that league's display name.
    pub found_league_name: Option<String>,
    /// The feed side resolved against the matched event.
    pub feed_side: Option<FeedSide>,
}

impl MatchOutcome {
    fn base(category: ResultCategory) -> Self {
        Self {
            category,
            filtered_reason: None,
            failed_reason: None,
            excluded_reason: None,
            match_method: None,
            event: None,
            detected_league: None,
            confidence: 0.0,
            origin_match_method: None,
            epg_program_start: None,
            epg_program_end: None,
            epg_program_title: None,
            stream_name: None,
            stream_id: None,
            detail: None,
            parsed_team1: None,
            parsed_team2: None,
            matched_side: None,
            time_only: false,
            found_league: None,
            found_league_name: None,
            feed_side: None,
        }
    }

    /// A filtered outcome.
    #[must_use]
    pub fn filtered(reason: FilteredReason) -> Self {
        Self { filtered_reason: Some(reason), ..Self::base(ResultCategory::Filtered) }
    }

    /// A failed outcome.
    #[must_use]
    pub fn failed(reason: FailedReason) -> Self {
        Self { failed_reason: Some(reason), ..Self::base(ResultCategory::Failed) }
    }

    /// A matched outcome. The detected league defaults to the event's league.
    #[must_use]
    pub fn matched(method: MatchMethod, event: Event) -> Self {
        let detected_league = Some(event.league.clone());
        Self {
            match_method: Some(method),
            event: Some(event),
            detected_league,
            confidence: 1.0,
            ..Self::base(ResultCategory::Matched)
        }
    }

    /// A matched outcome that is excluded because of lifecycle timing or
    /// configuration, carrying the match information for display.
    #[must_use]
    pub fn excluded(reason: ExcludedReason, matched: &Self) -> Self {
        Self {
            category: ResultCategory::Excluded,
            excluded_reason: Some(reason),
            match_method: matched.match_method,
            event: matched.event.clone(),
            detected_league: matched.detected_league.clone(),
            confidence: matched.confidence,
            origin_match_method: matched.origin_match_method.clone(),
            stream_name: matched.stream_name.clone(),
            stream_id: matched.stream_id,
            parsed_team1: matched.parsed_team1.clone(),
            parsed_team2: matched.parsed_team2.clone(),
            feed_side: matched.feed_side,
            ..Self::base(ResultCategory::Excluded)
        }
    }

    /// Sets the stream name, for chaining.
    #[must_use]
    pub fn with_stream_name(mut self, stream_name: &str) -> Self {
        self.stream_name = Some(stream_name.to_string());
        self
    }

    /// Sets the stream id, for chaining.
    #[must_use]
    pub fn with_stream_id(mut self, stream_id: i64) -> Self {
        self.stream_id = Some(stream_id);
        self
    }

    /// Sets the failure detail, for chaining.
    #[must_use]
    pub fn with_detail(mut self, detail: &str) -> Self {
        self.detail = Some(detail.to_string());
        self
    }

    /// Sets both parsed sides, for chaining.
    #[must_use]
    pub fn with_parsed_sides(mut self, team1: &str, team2: &str) -> Self {
        self.parsed_team1 = Some(team1.to_string());
        self.parsed_team2 = Some(team2.to_string());
        self
    }

    /// Sets the match confidence, for chaining.
    #[must_use]
    pub fn with_confidence(mut self, confidence: f64) -> Self {
        self.confidence = confidence;
        self
    }

    /// Sets the detected league, for chaining.
    #[must_use]
    pub fn with_detected_league(mut self, league: &str) -> Self {
        self.detected_league = Some(league.to_string());
        self
    }

    /// Whether this is a filtered outcome.
    #[must_use]
    pub fn is_filtered(&self) -> bool { self.category == ResultCategory::Filtered }

    /// Whether this is a failed outcome.
    #[must_use]
    pub fn is_failed(&self) -> bool { self.category == ResultCategory::Failed }

    /// Whether this is a matched outcome.
    #[must_use]
    pub fn is_matched(&self) -> bool { self.category == ResultCategory::Matched }

    /// Whether this is an excluded outcome.
    #[must_use]
    pub fn is_excluded(&self) -> bool { self.category == ResultCategory::Excluded }

    /// The reason carried by a filtered, failed or excluded outcome.
    #[must_use]
    pub fn reason(&self) -> Option<Reason> {
        if let Some(reason) = self.filtered_reason {
            return Some(Reason::Filtered(reason));
        }
        if let Some(reason) = self.failed_reason {
            return Some(Reason::Failed(reason));
        }
        self.excluded_reason.map(Reason::Excluded)
    }

    /// The stored name of the carried reason.
    #[must_use]
    pub fn reason_value(&self) -> Option<&'static str> { self.reason().map(|reason| reason.as_str()) }

    /// Whether this outcome belongs in the failed-matches table. Only real
    /// failures do; filtered streams are expected exclusions.
    #[must_use]
    pub fn should_record_as_failure(&self) -> bool { self.is_failed() }

    /// Whether this outcome counts toward the match rate. A filtered stream
    /// never entered matching, so it does not.
    #[must_use]
    pub fn affects_match_rate(&self) -> bool { self.is_matched() || self.is_failed() || self.is_excluded() }

    /// The human-readable description of the outcome.
    #[must_use]
    pub fn display_text(&self) -> String {
        if self.is_matched() {
            let method = self.match_method.map_or_else(|| "?".to_string(), |method| method.display().to_string());
            if self.match_method == Some(MatchMethod::Fuzzy) && self.confidence < 1.0 {
                return format!("{method} ({:.0}%)", self.confidence * 100.0);
            }
            return method;
        }
        if self.is_excluded() {
            let reason =
                self.excluded_reason.map_or_else(|| "excluded".to_string(), |reason| reason.display().to_string());
            if self.excluded_reason == Some(ExcludedReason::LeagueNotIncluded) {
                if let Some(name) = &self.found_league_name {
                    return format!("Found in {name} (not in group)");
                }
            }
            return match self.match_method {
                Some(method) => format!("{reason} (matched via {})", method.display()),
                None => reason,
            };
        }
        if let Some(reason) = self.failed_reason {
            return reason.display().to_string();
        }
        if let Some(reason) = self.filtered_reason {
            return reason.display().to_string();
        }
        format!("{:?}", self.category)
    }
}

/// A one-line-per-category summary of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultAggregator {
    pub matched: usize,
    pub excluded: usize,
    pub failed: usize,
    pub filtered: usize,
    pub by_method: BTreeMap<MatchMethod, usize>,
    pub by_excluded_reason: BTreeMap<ExcludedReason, usize>,
    pub by_failed_reason: BTreeMap<FailedReason, usize>,
    pub by_filtered_reason: BTreeMap<FilteredReason, usize>,
    /// Outcomes that entered matching, the match-rate denominator.
    pub eligible: usize,
}

impl ResultAggregator {
    /// Adds one outcome to the counts.
    pub fn add(&mut self, outcome: &MatchOutcome) {
        if outcome.is_matched() {
            self.matched += 1;
            if let Some(method) = outcome.match_method {
                *self.by_method.entry(method).or_default() += 1;
            }
        } else if outcome.is_excluded() {
            self.excluded += 1;
            if let Some(reason) = outcome.excluded_reason {
                *self.by_excluded_reason.entry(reason).or_default() += 1;
            }
            if let Some(method) = outcome.match_method {
                *self.by_method.entry(method).or_default() += 1;
            }
        } else if outcome.is_failed() {
            self.failed += 1;
            if let Some(reason) = outcome.failed_reason {
                *self.by_failed_reason.entry(reason).or_default() += 1;
            }
        } else if outcome.is_filtered() {
            self.filtered += 1;
            if let Some(reason) = outcome.filtered_reason {
                *self.by_filtered_reason.entry(reason).or_default() += 1;
            }
        }
        if outcome.affects_match_rate() {
            self.eligible += 1;
        }
    }

    /// Total outcomes processed.
    #[must_use]
    pub fn total(&self) -> usize { self.matched + self.excluded + self.failed + self.filtered }

    /// Matched share of the outcomes that entered matching, 0.0 to 1.0.
    #[must_use]
    pub fn match_rate(&self) -> f64 {
        if self.eligible == 0 {
            return 0.0;
        }
        self.matched as f64 / self.eligible as f64
    }

    /// The formatted multi-line summary.
    #[must_use]
    pub fn summary(&self) -> String {
        let total = self.total();
        let rate =
            if total > 0 { format!("{:.0}%", self.matched as f64 / total as f64 * 100.0) } else { "N/A".to_string() };
        let mut lines = vec![format!(
            "Match Results: {} matched, {} excluded, {} failed, {} filtered (rate: {rate})",
            self.matched, self.excluded, self.failed, self.filtered
        )];
        if !self.by_method.is_empty() {
            let mut methods: Vec<(&MatchMethod, &usize)> = self.by_method.iter().collect();
            methods.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
            let parts: Vec<String> =
                methods.iter().map(|(method, count)| format!("{}:{}", method.as_str(), count)).collect();
            lines.push(format!("  By method: {}", parts.join(", ")));
        }
        if !self.by_excluded_reason.is_empty() {
            let parts: Vec<String> = self
                .by_excluded_reason
                .iter()
                .map(|(reason, count)| format!("{}:{}", reason.as_str(), count))
                .collect();
            lines.push(format!("  Excluded: {}", parts.join(", ")));
        }
        if !self.by_failed_reason.is_empty() {
            let parts: Vec<String> =
                self.by_failed_reason.iter().map(|(reason, count)| format!("{}:{}", reason.as_str(), count)).collect();
            lines.push(format!("  Failed: {}", parts.join(", ")));
        }
        if !self.by_filtered_reason.is_empty() {
            let parts: Vec<String> = self
                .by_filtered_reason
                .iter()
                .map(|(reason, count)| format!("{}:{}", reason.as_str(), count))
                .collect();
            lines.push(format!("  Filtered: {}", parts.join(", ")));
        }
        lines.join("\n")
    }
}
