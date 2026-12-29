//! Team-vs-team matching: which scheduled event a stream's two sides name.
//!
//! Scoring is a token-set score over the two stream sides against the two
//! event teams, with three gates that the score alone cannot express:
//!
//! * a short stream side is an abbreviation and matches only by code;
//! * a stream that states its own date (and, with a known timezone, its start)
//!   refuses events on another day;
//! * the identity index refuses an event from a league these two sides cannot
//!   both play in.
//!
//! Among accepted candidates the order is: higher score, then the event whose
//! teams the stream names outright, then the event nearest the stream's stated
//! date and clock, then the future over the past, then the venue orientation.
//!
//! Everything here is pure: events, team lists and the target day arrive as
//! parameters, and no clock is read.

use crate::{
    matching::{
        candidate_index::tokenize,
        classifier::{ClassifiedStream, StreamCategory},
        constants, country,
        detection::DetectionKeywords,
        fuzz::token_set_ratio,
        identity::{residual_contradicts, span_key, Anchor, ExtraSurfaces, TeamIdentityIndex},
        normalizer::normalize_for_matching,
        result::{FailedReason, FilteredReason, MatchMethod, MatchOutcome},
    },
    model::Event,
};
use chrono::{Datelike, NaiveDate, NaiveTime, TimeZone};
use chrono_tz::Tz;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::OnceLock,
};

/// A stream that states its start may sit this many hours from the event it
/// names; beyond it the fixture is another game.
pub const STATED_TIME_GATE_HOURS: f64 = 14.0;

/// How close a dateless stream's stated clock must be to a candidate start
/// before the clock, rather than the day, decides between two fixtures.
pub const DATELESS_TIME_TOLERANCE_SECONDS: i64 = 30 * 60;

/// How far a team-only stream's events may sit from the target day.
pub const TEAM_ONLY_WINDOW_DAYS: i64 = 2;

/// How far a candidate may air from a guide programme's instant and still be
/// the same broadcast. The earliest an encore can start is after the live event
/// has run, so a 90-minute tolerance excludes it while absorbing the usual
/// pre-game lead-in.
pub const ANCHOR_MATCH_TOLERANCE_SECONDS: i64 = 90 * 60;

/// League/event tuning for the team matcher.
#[derive(Debug, Clone, PartialEq)]
pub struct TeamMatchSettings {
    /// Days ahead of the target day the run fetches events for.
    pub days_ahead: i64,
    /// Days behind the target day events are still matched.
    pub match_window_days: i64,
    pub high_confidence_threshold: f64,
    pub accept_with_date_threshold: f64,
    pub both_teams_threshold: f64,
    pub short_code_max_len: usize,
    pub stated_time_gate_hours: f64,
    pub dateless_time_tolerance_seconds: i64,
    pub team_only_window_days: i64,
    /// The leagues this group subscribes to; only used to refine a fixture veto.
    pub include_leagues: Option<BTreeSet<String>>,
}

impl Default for TeamMatchSettings {
    fn default() -> Self {
        Self {
            days_ahead: 3,
            match_window_days: constants::MATCH_WINDOW_DAYS,
            high_confidence_threshold: constants::HIGH_CONFIDENCE_THRESHOLD,
            accept_with_date_threshold: constants::ACCEPT_WITH_DATE_THRESHOLD,
            both_teams_threshold: constants::BOTH_TEAMS_THRESHOLD,
            short_code_max_len: constants::SHORT_CODE_MAX_LEN,
            stated_time_gate_hours: STATED_TIME_GATE_HOURS,
            dateless_time_tolerance_seconds: DATELESS_TIME_TOLERANCE_SECONDS,
            team_only_window_days: TEAM_ONLY_WINDOW_DAYS,
            include_leagues: None,
        }
    }
}

/// A user-defined alias: a stream spelling mapped to the provider's team name,
/// scoped to one league.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAlias {
    pub alias: String,
    pub team_name: String,
    pub league: String,
}

/// One candidate: a league and an event from it.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    pub league: &'a str,
    pub event: &'a Event,
}

/// Everything one matching attempt needs besides the candidates.
#[derive(Debug, Clone)]
pub struct TeamMatchContext<'a> {
    pub stream_name: String,
    pub stream_id: i64,
    pub target_date: NaiveDate,
    pub classified: &'a ClassifiedStream,
    /// The extracted sides; refinement writes back into these fields.
    pub team1: Option<String>,
    pub team2: Option<String>,
    pub user_tz: Tz,
    /// The timezone the stream's own date and clock are written in, when known.
    pub stream_tz: Option<Tz>,
    /// The broadcast instant of a guide programme, when matching against one.
    pub anchor_unix: Option<i64>,
}

/// Seconds from a guide programme's instant to the nearest airing of an event.
fn anchor_distance_seconds(event: &Event, anchor_unix: i64) -> i64 {
    let mut best = (event.start_unix - anchor_unix).abs();
    for session in &event.sessions {
        best = best.min((session.start_unix - anchor_unix).abs());
    }
    best
}

fn event_days(event: &Event, tz: &Tz) -> Vec<NaiveDate> {
    let mut days = Vec::new();
    if let Some(day) = crate::time::local_date(tz, event.start_unix) {
        days.push(day);
    }
    for session in &event.sessions {
        if let Some(day) = crate::time::local_date(tz, session.start_unix) {
            days.push(day);
        }
    }
    days
}

fn event_day(event: &Event, tz: &Tz) -> Option<NaiveDate> { crate::time::local_date(tz, event.start_unix) }

fn local_unix(tz: &Tz, date: NaiveDate, time: NaiveTime) -> Option<i64> {
    let naive = date.and_time(time);
    tz.from_local_datetime(&naive).earliest().map(|instant| instant.timestamp())
}

/// The weekdays a stream might write beside its own date.
const WEEKDAY_WORDS: [&[&str]; 7] = [
    &["mon", "monday"],
    &["tue", "tues", "tuesday"],
    &["wed", "weds", "wednesday"],
    &["thu", "thur", "thurs", "thursday"],
    &["fri", "friday"],
    &["sat", "saturday"],
    &["sun", "sunday"],
];

fn weekday_words(date: Option<NaiveDate>) -> BTreeSet<String> {
    let Some(date) = date else { return BTreeSet::new() };
    let index = date.weekday().num_days_from_monday() as usize;
    WEEKDAY_WORDS.get(index).map(|words| words.iter().map(|word| (*word).to_string()).collect()).unwrap_or_default()
}

pub(crate) fn is_short_code(normalized: &str, max_len: usize) -> bool {
    normalized.chars().count() <= max_len && !normalized.contains(' ')
}

fn resolve_alt_code(code: &str) -> &str { constants::canonical_team_code(code) }

fn resolve_alt_codes(tokens: BTreeSet<String>) -> BTreeSet<String> {
    let mut resolved = tokens.clone();
    for token in &tokens {
        let canonical = resolve_alt_code(token);
        if canonical != token {
            resolved.insert(canonical.to_string());
        }
    }
    resolved
}

pub(crate) fn side_code_tokens(team_name: &str) -> BTreeSet<String> {
    resolve_alt_codes(normalize_for_matching(team_name).split_whitespace().map(str::to_string).collect())
}

/// Normalized tokens of a side the stream itself writes as codes: upper-case
/// alphabetic tokens of 2 to 5 letters, or the whole side.
pub(crate) fn code_cased_tokens(raw_side: Option<&str>) -> BTreeSet<String> {
    let Some(raw_side) = raw_side else { return BTreeSet::new() };
    let tokens: Vec<&str> = raw_side.split_whitespace().collect();
    let mut coded: BTreeSet<String> = tokens
        .iter()
        .filter(|token| {
            token.chars().all(char::is_alphabetic)
                && **token == token.to_uppercase()
                && (2..=5).contains(&token.chars().count())
        })
        .map(|token| normalize_for_matching(token))
        .collect();
    if tokens.len() == 1 {
        if let Some(token) = tokens.first() {
            coded.insert(normalize_for_matching(token));
        }
    }
    coded.remove("");
    resolve_alt_codes(coded)
}

pub(crate) fn abbrev_equals(stream_code: &str, event_abbreviation: Option<&str>) -> bool {
    let Some(event_abbreviation) = event_abbreviation else { return false };
    let code = resolve_alt_code(stream_code);
    let event_code = normalize_for_matching(event_abbreviation);
    if constants::is_abbreviation_stopword(code) || constants::is_abbreviation_stopword(&event_code) {
        return false;
    }
    code == event_code
}

fn initialism(tokens: &[String]) -> String { tokens.iter().filter_map(|token| token.chars().next()).collect() }

/// Does the matchup text name the home side first for this sport?
fn matchup_home_first(sport: &str) -> bool {
    matches!(sport.trim().to_lowercase().as_str(), "soccer" | "rugby" | "cricket" | "australian-football")
}

pub(crate) fn normalize_alias_table() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        constants::team_aliases()
            .iter()
            .filter_map(|(alias, canonical)| {
                let key = normalize_for_matching(alias);
                (!key.is_empty()).then(|| (key, normalize_for_matching(canonical)))
            })
            .collect()
    })
}

pub(crate) fn team_patterns(team: &crate::model::Team) -> Vec<String> {
    let mut patterns = Vec::new();
    for form in [&team.name, &team.short_name, &team.abbreviation] {
        let normalized = normalize_for_matching(form);
        if normalized.chars().count() >= 2 && !patterns.contains(&normalized) {
            patterns.push(normalized);
        }
    }
    patterns
}

fn event_name(event: &Event) -> String { format!("{} vs {}", event.home.name, event.away.name) }

fn exact_name_forms(team: &crate::model::Team) -> BTreeSet<String> {
    [Some(team.name.as_str()), Some(team.short_name.as_str()), team.location.as_deref()]
        .into_iter()
        .flatten()
        .map(normalize_for_matching)
        .filter(|form| !form.is_empty())
        .collect()
}

pub(crate) fn exact_sides(team1_norm: Option<&str>, team2_norm: Option<&str>, event: &Event) -> i32 {
    let home = exact_name_forms(&event.home);
    let away = exact_name_forms(&event.away);
    let straight = i32::from(team1_norm.is_some_and(|side| home.contains(side)))
        + i32::from(team2_norm.is_some_and(|side| away.contains(side)));
    let swapped = i32::from(team1_norm.is_some_and(|side| away.contains(side)))
        + i32::from(team2_norm.is_some_and(|side| home.contains(side)));
    straight.max(swapped)
}

fn has_shared_name_token(stream_norm: &str, team: &crate::model::Team) -> bool {
    let stream_tokens: BTreeSet<&str> =
        stream_norm.split_whitespace().filter(|token| token.chars().count() > 2).collect();
    if stream_tokens.is_empty() {
        return false;
    }
    [&team.name, &team.short_name].iter().any(|name| {
        let normalized = normalize_for_matching(name);
        let tokens: BTreeSet<&str> = normalized.split_whitespace().filter(|token| token.chars().count() > 2).collect();
        !stream_tokens.is_disjoint(&tokens)
    })
}

fn strip_parentheticals(name: &str) -> String {
    static PATTERN: OnceLock<Option<fancy_regex::Regex>> = OnceLock::new();
    PATTERN
        .get_or_init(|| fancy_regex::Regex::new(r"\s*(?:\([^)]*\)|\[[^\]]*\])").ok())
        .as_ref()
        .map_or_else(|| name.trim().to_string(), |pattern| pattern.replace_all(name, "").trim().to_string())
}

pub(crate) fn leading_pipe_segment(name: &str) -> String {
    let head = name.split('|').next().unwrap_or(name).trim();
    if head.chars().count() >= 3 {
        head.to_string()
    } else {
        name.to_string()
    }
}

/// Scores one stream side against one event team.
///
/// The full name is scored first; the short name is scored only when the
/// stream's own residual words are consistent with what the full name carries
/// beyond the nickname, so two teams sharing a nickname stay distinguishable.
#[must_use]
pub fn best_name_score(stream_norm: &str, team: &crate::model::Team) -> f64 {
    let name_norm = normalize_for_matching(&team.name);
    let mut score =
        if residual_contradicts(stream_norm, &name_norm) { 0.0 } else { token_set_ratio(stream_norm, &name_norm) };
    let short_norm = normalize_for_matching(&team.short_name);
    if short_norm.is_empty() || short_norm == name_norm {
        return score;
    }
    let short_score = token_set_ratio(stream_norm, &short_norm);
    if short_score <= score {
        return score;
    }
    if short_name_leg_is_safe(stream_norm, &name_norm, &short_norm, &normalize_for_matching(&team.abbreviation)) {
        score = short_score;
    }
    score
}

fn short_name_leg_is_safe(stream_norm: &str, name_norm: &str, short_norm: &str, abbreviation: &str) -> bool {
    let short_tokens: BTreeSet<&str> = short_norm.split_whitespace().collect();
    let name_tokens: Vec<String> = name_norm.split_whitespace().map(str::to_string).collect();
    let discriminator: Vec<String> =
        name_tokens.iter().filter(|token| !short_tokens.contains(token.as_str())).cloned().collect();
    let stream_residual: Vec<&str> =
        stream_norm.split_whitespace().filter(|token| !short_tokens.contains(token)).collect();
    if stream_residual.is_empty() || discriminator.is_empty() {
        return true;
    }
    let mut allowed: BTreeSet<String> = discriminator.iter().cloned().collect();
    allowed.insert(initialism(&discriminator));
    allowed.insert(initialism(&name_tokens));
    if !abbreviation.is_empty() {
        allowed.insert(abbreviation.to_string());
    }
    stream_residual.iter().all(|token| allowed.contains(*token))
}

/// Matches a stream text against an event display name with the accept-with-date
/// threshold: order-independent, tolerant of the extra tokens a stream name
/// carries.
#[must_use]
pub fn match_event_name(stream_text: &str, name: &str, threshold: f64) -> (f64, bool) {
    let score = token_set_ratio(&normalize_for_matching(stream_text), &normalize_for_matching(name));
    (score, score >= threshold)
}

/// One candidate's rank-relevant measurements.
#[derive(Debug, Clone, Copy)]
struct Rank {
    score: f64,
    exact_sides: i32,
    stream_date_distance: i32,
    anchor_distance: i64,
    time_distance: i64,
    is_future: bool,
    date_distance: i32,
    away_home_orientation: bool,
}

/// The team-vs-team scorer.
pub struct TeamMatcher<'a> {
    settings: &'a TeamMatchSettings,
    identity: Option<&'a TeamIdentityIndex>,
    /// `(normalized alias, league)` -> canonical name.
    user_aliases: HashMap<(String, String), String>,
    /// `normalized alias` -> `(canonical name, league)`.
    reverse_aliases: HashMap<String, Vec<(String, String)>>,
    alias_surfaces: ExtraSurfaces,
    keywords: &'a DetectionKeywords,
}

impl<'a> TeamMatcher<'a> {
    /// Builds a matcher over the given team index, user aliases and keywords.
    #[must_use]
    pub fn new(
        settings: &'a TeamMatchSettings,
        identity: Option<&'a TeamIdentityIndex>,
        user_aliases: &[UserAlias],
        keywords: &'a DetectionKeywords,
    ) -> Self {
        let mut forward = HashMap::new();
        let mut reverse: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut surfaces: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
        for alias in user_aliases {
            let key = normalize_for_matching(&alias.alias);
            let canonical = normalize_for_matching(&alias.team_name);
            if key.is_empty() || canonical.is_empty() {
                continue;
            }
            forward.insert((key.clone(), alias.league.clone()), canonical.clone());
            reverse.entry(key.clone()).or_default().push((canonical.clone(), alias.league.clone()));
            let span = span_key(&alias.alias);
            if !span.is_empty() {
                let names = surfaces.entry(span).or_default();
                if !names.contains(&canonical) {
                    names.push(canonical);
                }
            }
        }
        Self {
            settings,
            identity,
            user_aliases: forward,
            reverse_aliases: reverse,
            alias_surfaces: ExtraSurfaces(surfaces),
            keywords,
        }
    }

    /// The settings this matcher runs with.
    #[must_use]
    pub fn settings(&self) -> &TeamMatchSettings { self.settings }

    /// Scores a stream text against an event display name, using the configured
    /// accept-with-date threshold.
    #[must_use]
    pub fn match_event_name(&self, stream_text: &str, name: &str) -> (f64, bool) {
        match_event_name(stream_text, name, self.settings.accept_with_date_threshold)
    }

    /// Matches a two-sided stream against one league's events.
    #[must_use]
    pub fn match_single_league(
        &self,
        ctx: &mut TeamMatchContext<'_>,
        league: &str,
        candidates: &[Candidate<'_>],
    ) -> MatchOutcome {
        if ctx.classified.category != StreamCategory::TeamVsTeam {
            return MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id);
        }
        if candidates.is_empty() {
            return self.no_events_outcome(ctx, &format!("No events in {league} for {}", ctx.target_date));
        }
        self.match_against_candidates(ctx, candidates, &BTreeSet::new())
    }

    /// Matches a two-sided stream against several leagues, narrowed by any
    /// league hint the stream carries.
    #[must_use]
    pub fn match_multi_league(
        &self,
        ctx: &mut TeamMatchContext<'_>,
        enabled_leagues: &[String],
        candidates: &[Candidate<'_>],
    ) -> MatchOutcome {
        if ctx.classified.category != StreamCategory::TeamVsTeam {
            return MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id);
        }
        let (searched, hinted) = match ctx.classified.league_hint.as_ref() {
            None => (enabled_leagues.to_vec(), BTreeSet::new()),
            Some(hint) => {
                let hint_leagues: Vec<String> = hint.iter().map(str::to_string).collect();
                let valid: Vec<String> =
                    hint_leagues.iter().filter(|league| enabled_leagues.contains(league)).cloned().collect();
                if valid.is_empty() {
                    return MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                        .with_stream_name(&ctx.stream_name)
                        .with_stream_id(ctx.stream_id)
                        .with_detail(&format!("League '{}' not in enabled leagues", hint_leagues.join(", ")));
                }
                (valid.clone(), valid.into_iter().collect())
            }
        };
        let narrowed: Vec<Candidate<'_>> = candidates
            .iter()
            .copied()
            .filter(|candidate| searched.iter().any(|league| league == candidate.league))
            .collect();
        if narrowed.is_empty() {
            return self.no_events_outcome(ctx, &format!("No events in any league for {}", ctx.target_date));
        }
        self.match_against_candidates(ctx, &narrowed, &hinted)
    }

    fn no_events_outcome(&self, ctx: &TeamMatchContext<'_>, detail: &str) -> MatchOutcome {
        MatchOutcome::failed(FailedReason::NoEventFound)
            .with_stream_name(&ctx.stream_name)
            .with_stream_id(ctx.stream_id)
            .with_detail(detail)
            .with_parsed_sides(ctx.team1.as_deref().unwrap_or(""), ctx.team2.as_deref().unwrap_or(""))
    }

    /// Strips provider junk from both extracted sides before anything reads
    /// them, when the identity index can place a team in them.
    fn refine_sides(&self, ctx: &mut TeamMatchContext<'_>) {
        let (Some(team1), Some(team2)) = (ctx.team1.clone(), ctx.team2.clone()) else { return };
        let Some(index) = self.identity else { return };
        let junk = weekday_words(ctx.classified.normalized.extracted_date);
        let refined1 = index.refine_side(&team1, Anchor::End, &junk, &self.alias_surfaces);
        let refined2 = index.refine_side(&team2, Anchor::Start, &junk, &self.alias_surfaces);
        if let Some(refined) = refined1 {
            ctx.team1 = Some(refined);
        }
        if let Some(refined) = refined2 {
            ctx.team2 = Some(refined);
        }
    }

    /// Resolves a team name through user aliases, then built-in aliases, then
    /// country names.
    #[must_use]
    pub fn resolve_alias(&self, team_name: &str, league: Option<&str>) -> Option<String> {
        let normalized = normalize_for_matching(team_name);
        if normalized.is_empty() {
            return None;
        }
        if let Some(league) = league {
            if let Some(canonical) = self.user_aliases.get(&(normalized.clone(), league.to_string())) {
                return Some(canonical.clone());
            }
        }
        if let Some(canonical) = normalize_alias_table().get(&normalized) {
            return Some(canonical.clone());
        }
        country::resolve(&normalized).map(str::to_string)
    }

    /// Both sides resolved, and both canonical names appear in one of the
    /// event's team patterns.
    fn check_alias_match(&self, team1: Option<&str>, team2: Option<&str>, event: &Event) -> Option<(MatchMethod, f64)> {
        if team1.is_none() && team2.is_none() {
            return None;
        }
        let canonical1 = team1.and_then(|team| self.resolve_alias(team, Some(event.league.as_str())));
        let canonical2 = team2.and_then(|team| self.resolve_alias(team, Some(event.league.as_str())));
        match (team1, team2) {
            (Some(_), Some(_)) if !(canonical1.is_some() && canonical2.is_some()) => return None,
            (Some(_), None) | (None, Some(_)) if !(canonical1.is_some() || canonical2.is_some()) => return None,
            _ => {}
        }
        let home = team_patterns(&event.home);
        let away = team_patterns(&event.away);
        let hits = |canonical: &str| home.iter().chain(away.iter()).any(|pattern| pattern.contains(canonical));
        let team1_match = canonical1.as_deref().is_some_and(hits);
        let team2_match = canonical2.as_deref().is_some_and(hits);
        match (team1, team2) {
            (Some(_), Some(_)) if team1_match && team2_match => Some((MatchMethod::Alias, 100.0)),
            (Some(_), None) if team1_match => Some((MatchMethod::Alias, 100.0)),
            (None, Some(_)) if team2_match => Some((MatchMethod::Alias, 100.0)),
            _ => None,
        }
    }

    pub(crate) fn check_abbreviation_match(
        &self,
        team1: Option<&str>,
        team2: Option<&str>,
        event: &Event,
        code_tokens: (BTreeSet<String>, BTreeSet<String>),
    ) -> Option<(MatchMethod, f64)> {
        let home = normalize_for_matching(&event.home.abbreviation);
        let away = normalize_for_matching(&event.away.abbreviation);
        if home.chars().count() < 2 || away.chars().count() < 2 {
            return None;
        }
        let tokens1: BTreeSet<String> =
            team1.map(side_code_tokens).unwrap_or_default().intersection(&code_tokens.0).cloned().collect();
        let tokens2: BTreeSet<String> =
            team2.map(side_code_tokens).unwrap_or_default().intersection(&code_tokens.1).cloned().collect();
        let valid_hit = |abbreviation: &str, tokens: &BTreeSet<String>| {
            if abbreviation.is_empty() {
                return false;
            }
            if constants::is_abbreviation_stopword(abbreviation) && tokens.len() > 1 {
                return false;
            }
            tokens.contains(abbreviation)
        };
        if team1.is_some() && team2.is_some() {
            let straight = valid_hit(&home, &tokens1) && valid_hit(&away, &tokens2);
            let swapped = valid_hit(&away, &tokens1) && valid_hit(&home, &tokens2);
            if straight || swapped {
                return Some((MatchMethod::Fuzzy, 100.0));
            }
            return None;
        }
        if home.chars().count() < 3 || away.chars().count() < 3 {
            return None;
        }
        let tokens = tokens1.iter().chain(tokens2.iter()).cloned().collect::<BTreeSet<_>>();
        ((!constants::is_abbreviation_stopword(&home) && tokens.contains(&home))
            || (!constants::is_abbreviation_stopword(&away) && tokens.contains(&away)))
        .then_some((MatchMethod::Fuzzy, 100.0))
    }

    fn match_teams_to_event(
        &self,
        team1: Option<&str>,
        team2: Option<&str>,
        event: &Event,
        code_tokens: (BTreeSet<String>, BTreeSet<String>),
    ) -> Option<(MatchMethod, f64)> {
        self.check_abbreviation_match(team1, team2, event, code_tokens.clone())
            .or_else(|| self.score_teams_against_event(team1, team2, event, code_tokens))
    }

    fn side_score(
        &self,
        stream_norm: &str,
        event_team: &crate::model::Team,
        event_league: &str,
        coded: &BTreeSet<String>,
    ) -> f64 {
        let canonical = self.resolve_alias(stream_norm, Some(event_league));
        let alias_score = canonical.as_deref().map_or(0.0, |canonical| best_name_score(canonical, event_team));
        let short_code = is_short_code(stream_norm, self.settings.short_code_max_len);
        let base = if short_code {
            if abbrev_equals(stream_norm, Some(&event_team.abbreviation)) {
                100.0
            } else {
                0.0
            }
        } else {
            let mut base = best_name_score(stream_norm, event_team);
            if coded.contains(stream_norm)
                && !stream_norm.contains(' ')
                && abbrev_equals(stream_norm, Some(&event_team.abbreviation))
            {
                base = 100.0;
            }
            base
        };
        let score = base.max(alias_score);
        if canonical.is_none()
            && self.settings.both_teams_threshold <= score
            && score < self.settings.high_confidence_threshold
            && !has_shared_name_token(stream_norm, event_team)
        {
            return 0.0;
        }
        score
    }

    pub(crate) fn score_teams_against_event(
        &self,
        team1: Option<&str>,
        team2: Option<&str>,
        event: &Event,
        code_tokens: (BTreeSet<String>, BTreeSet<String>),
    ) -> Option<(MatchMethod, f64)> {
        match (team1, team2) {
            (Some(team1), Some(team2)) => {
                let first = normalize_for_matching(team1);
                let second = normalize_for_matching(team2);
                let coded: BTreeSet<String> = code_tokens.0.union(&code_tokens.1).cloned().collect();
                let first_home = self.side_score(&first, &event.home, &event.league, &coded);
                let first_away = self.side_score(&first, &event.away, &event.league, &coded);
                if first_home.max(first_away) < self.settings.both_teams_threshold {
                    return None;
                }
                let second_home = self.side_score(&second, &event.home, &event.league, &coded);
                let second_away = self.side_score(&second, &event.away, &event.league, &coded);
                let straight = first_home.min(second_away);
                let swapped = first_away.min(second_home);
                let best = straight.max(swapped);
                (best >= self.settings.both_teams_threshold).then_some((MatchMethod::Fuzzy, best))
            }
            (Some(single), None) | (None, Some(single)) => {
                let single_norm = normalize_for_matching(single);
                if let Some(canonical) = self.resolve_alias(&single_norm, Some(event.league.as_str())) {
                    let score = token_set_ratio(&canonical, &normalize_for_matching(&event_name(event)));
                    if score >= self.settings.high_confidence_threshold {
                        return Some((MatchMethod::Fuzzy, score));
                    }
                }
                if is_short_code(&single_norm, self.settings.short_code_max_len) {
                    if single_norm.chars().count() >= 3
                        && (abbrev_equals(&single_norm, Some(&event.home.abbreviation))
                            || abbrev_equals(&single_norm, Some(&event.away.abbreviation)))
                    {
                        return Some((MatchMethod::Fuzzy, 100.0));
                    }
                    return None;
                }
                let score = token_set_ratio(&single_norm, &normalize_for_matching(&event_name(event)));
                (score >= self.settings.high_confidence_threshold).then_some((MatchMethod::Fuzzy, score))
            }
            (None, None) => None,
        }
    }

    pub(crate) fn score_single_team_against_event(
        &self,
        team_norm: &str,
        event: &Event,
    ) -> Option<(f64, &'static str)> {
        let (home_score, away_score) = if is_short_code(team_norm, self.settings.short_code_max_len) {
            if team_norm.chars().count() < 3 {
                return None;
            }
            (
                if abbrev_equals(team_norm, Some(&event.home.abbreviation)) { 100.0 } else { 0.0 },
                if abbrev_equals(team_norm, Some(&event.away.abbreviation)) { 100.0 } else { 0.0 },
            )
        } else {
            (best_name_score(team_norm, &event.home), best_name_score(team_norm, &event.away))
        };
        let (mut home_score, mut away_score) = (home_score, away_score);
        if let Some(canonical) = self.resolve_alias(team_norm, Some(event.league.as_str())) {
            home_score = home_score.max(best_name_score(&canonical, &event.home));
            away_score = away_score.max(best_name_score(&canonical, &event.away));
        }
        let home_matches = home_score >= self.settings.high_confidence_threshold;
        let away_matches = away_score >= self.settings.high_confidence_threshold;
        match (home_matches, away_matches) {
            (true, false) => Some((home_score, "home")),
            (false, true) => Some((away_score, "away")),
            _ => None,
        }
    }

    fn fixture_leagues(&self, ctx: &TeamMatchContext<'_>) -> Option<BTreeSet<String>> {
        let index = self.identity?;
        let base = index.fixture_leagues(ctx.team1.as_deref(), ctx.team2.as_deref())?;
        Some(base.union(&self.alias_fixture_leagues(index, ctx)).cloned().collect())
    }

    fn alias_fixture_leagues(&self, index: &TeamIdentityIndex, ctx: &TeamMatchContext<'_>) -> BTreeSet<String> {
        let (Some(team1), Some(team2)) = (ctx.team1.as_deref(), ctx.team2.as_deref()) else { return BTreeSet::new() };
        if self.reverse_aliases.is_empty() {
            return BTreeSet::new();
        }
        let norm1 = normalize_for_matching(team1);
        let norm2 = normalize_for_matching(team2);
        let alias1 = self.reverse_aliases.get(&norm1);
        let alias2 = self.reverse_aliases.get(&norm2);
        if alias1.is_none() && alias2.is_none() {
            return BTreeSet::new();
        }
        let mut reads1: Vec<(&str, Option<&str>)> = vec![(team1, None)];
        let mut reads2: Vec<(&str, Option<&str>)> = vec![(team2, None)];
        for (canonical, league) in alias1.into_iter().flatten() {
            reads1.push((canonical.as_str(), Some(league.as_str())));
        }
        for (canonical, league) in alias2.into_iter().flatten() {
            reads2.push((canonical.as_str(), Some(league.as_str())));
        }
        let mut found = BTreeSet::new();
        for (text1, league1) in &reads1 {
            for (text2, league2) in &reads2 {
                if league1.is_none() && league2.is_none() {
                    continue;
                }
                let pinned: BTreeSet<&str> = [*league1, *league2].into_iter().flatten().collect();
                if pinned.len() > 1 {
                    continue;
                }
                if let Some(leagues) = index.fixture_leagues(Some(text1), Some(text2)) {
                    found.extend(leagues.into_iter().filter(|league| pinned.contains(league.as_str())));
                }
            }
        }
        found
    }

    fn identity_leagues(&self, team: Option<&str>) -> Option<BTreeSet<String>> {
        let index = self.identity?;
        let resolution = index.resolve(team);
        resolution.exact.then(|| resolution.leagues())
    }

    fn fixture_vetoes(&self, fixture_leagues: Option<&BTreeSet<String>>, league: &str) -> bool {
        let Some(fixture_leagues) = fixture_leagues else { return false };
        if fixture_leagues.contains(league) {
            return false;
        }
        self.identity.is_some_and(|index| index.knows_league(league))
    }

    fn has_away_home_orientation(&self, ctx: &TeamMatchContext<'_>, event: &Event) -> bool {
        let separator = ctx.classified.separator_found.as_deref().unwrap_or("").trim().to_lowercase();
        let (Some(team1), Some(team2)) = (ctx.team1.as_deref(), ctx.team2.as_deref()) else { return false };
        let (first, second) = if separator == "@" || separator == "at" {
            (&event.away, &event.home)
        } else if separator.starts_with("vs") {
            if matchup_home_first(&event.sport) {
                (&event.home, &event.away)
            } else {
                (&event.away, &event.home)
            }
        } else {
            return false;
        };
        let side_matches = |team_name: &str, event_team: &crate::model::Team| {
            let canonical = self.resolve_alias(team_name, Some(event.league.as_str()));
            let candidate = normalize_for_matching(canonical.as_deref().unwrap_or(team_name));
            abbrev_equals(&candidate, Some(&event_team.abbreviation))
                || best_name_score(&candidate, event_team) >= self.settings.both_teams_threshold
        };
        side_matches(team1, first) && side_matches(team2, second)
    }

    fn stated_start_gap_hours(&self, ctx: &TeamMatchContext<'_>, event: &Event) -> f64 {
        let normalized = &ctx.classified.normalized;
        let (Some(date), Some(time), Some(stream_tz)) =
            (normalized.extracted_date, normalized.extracted_time, ctx.stream_tz)
        else {
            return 0.0;
        };
        if event.time_tbd {
            return 0.0;
        }
        let Some(stated) = local_unix(&stream_tz, date, time) else { return 0.0 };
        anchor_distance_seconds(event, stated) as f64 / 3600.0
    }

    /// Scores every candidate and returns the best match, or the most specific
    /// failure reason.
    #[must_use]
    pub fn match_against_candidates(
        &self,
        ctx: &mut TeamMatchContext<'_>,
        candidates: &[Candidate<'_>],
        hinted_leagues: &BTreeSet<String>,
    ) -> MatchOutcome {
        self.refine_sides(ctx);
        let team1_normalized = ctx.team1.as_deref().map(normalize_for_matching).filter(|team| !team.is_empty());
        let team2_normalized = ctx.team2.as_deref().map(normalize_for_matching).filter(|team| !team.is_empty());
        if team1_normalized.is_none() && team2_normalized.is_none() {
            return MatchOutcome::failed(FailedReason::TeamsNotParsed)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detail("No team names extracted");
        }

        let stripped = prepare_stripped_fallback(
            ctx.team1.as_deref(),
            ctx.team2.as_deref(),
            team1_normalized.as_deref(),
            team2_normalized.as_deref(),
        );
        let pipe = prepare_pipe_fallback(
            ctx.team1.as_deref(),
            ctx.team2.as_deref(),
            team1_normalized.as_deref(),
            team2_normalized.as_deref(),
        );
        let clean = prepare_clean_fallback(
            ctx.team1.as_deref(),
            ctx.team2.as_deref(),
            team1_normalized.as_deref(),
            team2_normalized.as_deref(),
        );
        let code_tokens = (code_cased_tokens(ctx.team1.as_deref()), code_cased_tokens(ctx.team2.as_deref()));

        let normalized = &ctx.classified.normalized;
        let has_date = normalized.extracted_date.is_some();
        let states_venue = matches!(
            ctx.classified.separator_found.as_deref().unwrap_or("").trim().to_lowercase().as_str(),
            "@" | "at"
        );
        let fixture_leagues = self.fixture_leagues(ctx);

        let mut best: Option<(&Event, String, MatchMethod, Rank)> = None;
        let mut best_rank: Option<Rank> = None;
        let mut date_rejected = 0usize;
        let mut fixture_rejected = 0usize;
        let mut gated_rejected = 0usize;
        let mut scored = 0usize;

        for candidate in candidates {
            let event = candidate.event;
            if let Some(anchor) = ctx.anchor_unix {
                if anchor_distance_seconds(event, anchor) > ANCHOR_MATCH_TOLERANCE_SECONDS {
                    gated_rejected += 1;
                    continue;
                }
            }
            let Some(event_date) = event_day(event, &ctx.user_tz) else { continue };
            if event_date < ctx.target_date - chrono::Duration::days(self.settings.match_window_days) {
                gated_rejected += 1;
                continue;
            }
            let compare_tz = ctx.stream_tz.unwrap_or(ctx.user_tz);
            let stream_date_distance = normalized.extracted_date.map_or(0, |stream_date| {
                event_days(event, &compare_tz)
                    .into_iter()
                    .map(|day| (stream_date - day).num_days().unsigned_abs() as i32)
                    .min()
                    .unwrap_or(i32::MAX)
            });
            if ctx.classified.league_hint.is_none() {
                if let Some(hint) = &ctx.classified.sport_hint {
                    if !sport_hint_matches(hint, &event.sport) {
                        gated_rejected += 1;
                        continue;
                    }
                }
            }
            if self.fixture_vetoes(fixture_leagues.as_ref(), &event.league) && !hinted_leagues.contains(&event.league) {
                fixture_rejected += 1;
                continue;
            }
            scored += 1;

            let mut matched = self.check_alias_match(team1_normalized.as_deref(), team2_normalized.as_deref(), event);
            if matched.is_none() {
                matched = self.match_teams_to_event(
                    team1_normalized.as_deref(),
                    team2_normalized.as_deref(),
                    event,
                    code_tokens.clone(),
                );
            }
            if matched.is_none() && stripped.2 {
                matched =
                    self.match_teams_to_event(stripped.0.as_deref(), stripped.1.as_deref(), event, code_tokens.clone());
            }
            if matched.is_none() && pipe.2 {
                matched = self.match_teams_to_event(pipe.0.as_deref(), pipe.1.as_deref(), event, code_tokens.clone());
            }
            if matched.is_none() && clean.2 {
                matched = self.match_teams_to_event(clean.0.as_deref(), clean.1.as_deref(), event, code_tokens.clone());
            }

            if let Some((_method, _score)) = &matched {
                if stream_date_distance > 1 && normalized.extracted_date.is_some() && normalized.extracted_date_trusted
                {
                    date_rejected += 1;
                    continue;
                }
                if ctx.stream_tz.is_some()
                    && normalized.extracted_date_trusted
                    && self.stated_start_gap_hours(ctx, event) > self.settings.stated_time_gate_hours
                {
                    date_rejected += 1;
                    continue;
                }
            }

            let Some((method, score)) = matched else { continue };
            let days_from_target = (event_date - ctx.target_date).num_days();
            let is_future = days_from_target >= 0;
            let date_distance = days_from_target.unsigned_abs() as i32;
            let time_distance = normalized.extracted_time.map_or(999_999, |time| {
                let time_tz = ctx.stream_tz.unwrap_or(ctx.user_tz);
                let Some(reference_date) = event_day(event, &time_tz) else { return 999_999 };
                local_unix(&time_tz, reference_date, time)
                    .map_or(999_999, |stream_instant| (event.start_unix - stream_instant).abs())
            });
            let rank = Rank {
                score,
                exact_sides: exact_sides(team1_normalized.as_deref(), team2_normalized.as_deref(), event),
                stream_date_distance,
                anchor_distance: ctx.anchor_unix.map_or(999_999_999, |anchor| anchor_distance_seconds(event, anchor)),
                time_distance,
                is_future,
                date_distance,
                away_home_orientation: self.has_away_home_orientation(ctx, event),
            };
            let better = match &best_rank {
                None => true,
                Some(previous) => is_better_rank(
                    &rank,
                    previous,
                    has_date,
                    states_venue,
                    normalized.extracted_time.is_some(),
                    ctx.anchor_unix.is_some(),
                    self.settings.dateless_time_tolerance_seconds,
                ),
            };
            if better {
                best = Some((event, candidate.league.to_string(), method, rank));
                best_rank = Some(rank);
            }
        }

        if let Some((event, league, method, rank)) = best {
            return MatchOutcome::matched(method, event.clone())
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detected_league(&league)
                .with_confidence(rank.score / 100.0)
                .with_parsed_sides(ctx.team1.as_deref().unwrap_or(""), ctx.team2.as_deref().unwrap_or(""));
        }

        let stream_date = normalized.extracted_date;
        let reason = if team1_normalized.is_some() && team2_normalized.is_none() {
            FailedReason::Team2NotFound
        } else if team2_normalized.is_some() && team1_normalized.is_none() {
            FailedReason::Team1NotFound
        } else if date_rejected > 0 {
            FailedReason::DateMismatch
        } else if stream_date.is_some_and(|date| {
            normalized.extracted_date_trusted && (date - ctx.target_date).num_days() > self.settings.days_ahead
        }) {
            FailedReason::EventBeyondWindow
        } else if fixture_rejected > 0 {
            match &fixture_leagues {
                Some(leagues)
                    if self.settings.include_leagues.as_ref().is_some_and(|included| leagues.is_disjoint(included)) =>
                {
                    FailedReason::FixtureLeagueNotSubscribed
                }
                _ => FailedReason::FixtureNotInLeague,
            }
        } else if gated_rejected > 0 && scored == 0 {
            FailedReason::CandidatesGated
        } else {
            FailedReason::NoEventFound
        };
        let mut outcome = MatchOutcome::failed(reason)
            .with_stream_name(&ctx.stream_name)
            .with_stream_id(ctx.stream_id)
            .with_parsed_sides(ctx.team1.as_deref().unwrap_or(""), ctx.team2.as_deref().unwrap_or(""));
        let detail = format!(
            "candidates={} scored={} date_rejected={date_rejected} fixture_rejected={fixture_rejected} gated={gated_rejected}",
            candidates.len(),
            scored
        );
        outcome.detail = Some(detail);
        if reason == FailedReason::FixtureLeagueNotSubscribed {
            if let Some(leagues) = &fixture_leagues {
                outcome.detail = Some(format!(
                    "{}; fixture needs unsubscribed league(s): {}",
                    outcome.detail.unwrap_or_default(),
                    leagues.iter().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        outcome
    }

    /// A single branded team's events in the window, one outcome per event.
    #[must_use]
    pub fn match_team_only(
        &self,
        ctx: &mut TeamMatchContext<'_>,
        enabled_leagues: &[String],
        candidates: &[Candidate<'_>],
    ) -> Vec<MatchOutcome> {
        if ctx.classified.category != StreamCategory::TeamOnly {
            return vec![MatchOutcome::filtered(FilteredReason::NotEvent)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)];
        }
        let searched: Vec<String> = match ctx.classified.league_hint.as_ref() {
            None => enabled_leagues.to_vec(),
            Some(hint) => {
                let valid: Vec<String> = hint
                    .iter()
                    .filter(|league| enabled_leagues.iter().any(|enabled| enabled == league))
                    .map(str::to_string)
                    .collect();
                if valid.is_empty() {
                    return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
                        .with_stream_name(&ctx.stream_name)
                        .with_stream_id(ctx.stream_id)];
                }
                valid
            }
        };
        let window = self.settings.team_only_window_days;
        let in_window: Vec<&Candidate<'_>> = candidates
            .iter()
            .filter(|candidate| searched.iter().any(|league| league == candidate.league))
            .filter(|candidate| {
                event_day(candidate.event, &ctx.user_tz)
                    .is_some_and(|day| (day - ctx.target_date).num_days().unsigned_abs() as i64 <= window)
            })
            .collect();
        let Some(team) = ctx.classified.team1.as_deref().filter(|team| !team.is_empty()) else {
            return vec![MatchOutcome::failed(FailedReason::TeamsNotParsed)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detail("No team candidate extracted")];
        };
        if in_window.is_empty() {
            return vec![MatchOutcome::failed(FailedReason::NoEventFound)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detail(&format!("No events in window ±{window}d for {}", ctx.target_date))];
        }
        let identity_leagues =
            if ctx.classified.league_hint.is_some() { None } else { self.identity_leagues(Some(team)) };
        let team_norm = normalize_for_matching(team);
        let mut outcomes = Vec::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut identity_rejected = 0usize;
        let mut scored = 0usize;
        for candidate in in_window {
            let event = candidate.event;
            if !seen.insert(event.id.as_str()) {
                continue;
            }
            if let Some(anchor) = ctx.anchor_unix {
                if anchor_distance_seconds(event, anchor) > ANCHOR_MATCH_TOLERANCE_SECONDS {
                    continue;
                }
            }
            if self.fixture_vetoes(identity_leagues.as_ref(), &event.league) {
                identity_rejected += 1;
                continue;
            }
            scored += 1;
            let Some((score, side)) = self.score_single_team_against_event(&team_norm, event) else { continue };
            let mut outcome = MatchOutcome::matched(MatchMethod::Fuzzy, event.clone())
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detected_league(candidate.league)
                .with_confidence(score / 100.0);
            outcome.parsed_team1 = Some(team.to_string());
            outcome.matched_side = Some(side.to_string());
            outcomes.push(outcome);
        }
        if !outcomes.is_empty() {
            return outcomes;
        }
        if identity_rejected > 0 && scored == 0 {
            let reason = match &identity_leagues {
                Some(leagues)
                    if self.settings.include_leagues.as_ref().is_some_and(|included| leagues.is_disjoint(included)) =>
                {
                    FailedReason::FixtureLeagueNotSubscribed
                }
                _ => FailedReason::FixtureNotInLeague,
            };
            let plays_in = identity_leagues
                .as_ref()
                .map(|leagues| leagues.iter().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            return vec![MatchOutcome::failed(reason)
                .with_stream_name(&ctx.stream_name)
                .with_stream_id(ctx.stream_id)
                .with_detail(&format!(
                    "'{team}' plays in {plays_in}; {identity_rejected} candidate(s) in other leagues skipped"
                ))];
        }
        vec![MatchOutcome::failed(FailedReason::NoEventFound)
            .with_stream_name(&ctx.stream_name)
            .with_stream_id(ctx.stream_id)
            .with_detail(&format!("No event found for team '{team}'"))]
    }

    /// The words a stream side can be recognized by when candidates are
    /// narrowed: the side's own words plus the words of every canonical name,
    /// country or code an alias gives it.
    ///
    /// Adding words only widens the shortlist, so an alias a nickname stream
    /// would have matched by is never narrowed away before scoring sees it.
    #[must_use]
    pub(crate) fn candidate_tokens(&self, team1: Option<&str>, team2: Option<&str>) -> BTreeSet<String> {
        let text = format!("{} {}", team1.unwrap_or_default(), team2.unwrap_or_default());
        let mut tokens = tokenize(&text);
        tokens.extend(self.alias_tokens(team1));
        tokens.extend(self.alias_tokens(team2));
        tokens
    }

    /// Words of every canonical name or code an alias gives this side, from
    /// the user table, the built-in table and the country table.
    fn alias_tokens(&self, side: Option<&str>) -> BTreeSet<String> {
        let Some(side) = side.filter(|side| !side.trim().is_empty()) else { return BTreeSet::new() };
        let key = normalize_for_matching(side);
        let mut names: Vec<String> = Vec::new();
        for (canonical, _league) in self.reverse_aliases.get(&key).into_iter().flatten() {
            names.push(canonical.clone());
        }
        if let Some(canonical) = normalize_alias_table().get(&key) {
            names.push(canonical.clone());
        }
        let side_tokens = tokenize(side);
        if let Some(country) = country::resolve(side) {
            names.push(country.to_string());
        } else {
            for token in &side_tokens {
                if let Some(country) = country::resolve(token) {
                    names.push(country.to_string());
                }
            }
        }
        let mut found: BTreeSet<String> = BTreeSet::new();
        for name in &names {
            found.extend(tokenize(name));
        }
        for token in &side_tokens {
            let alternate = constants::canonical_team_code(token);
            if alternate != token && !constants::is_abbreviation_stopword(alternate) {
                found.insert(alternate.to_string());
            }
        }
        for code in code_cased_tokens(Some(side)) {
            let length = code.chars().count();
            if (2..=5).contains(&length)
                && code.chars().all(char::is_alphabetic)
                && !constants::is_abbreviation_stopword(&code)
            {
                found.insert(code);
            }
        }
        found
    }

    /// Keyword tables this matcher was built with.
    #[must_use]
    pub fn keywords(&self) -> &DetectionKeywords { self.keywords }
}

fn sport_hint_matches(hint: &crate::matching::Hint, event_sport: &str) -> bool {
    let event_sport = event_sport.trim().to_lowercase();
    hint.iter().any(|sport| sport.trim().to_lowercase() == event_sport)
}

fn prepare_stripped_fallback(
    raw_team1: Option<&str>,
    raw_team2: Option<&str>,
    norm_team1: Option<&str>,
    norm_team2: Option<&str>,
) -> (Option<String>, Option<String>, bool) {
    let strip = |raw: Option<&str>, normalized: Option<&str>| -> Option<String> {
        let raw = raw?;
        if !raw.contains('(') && !raw.contains('[') {
            return normalized.map(str::to_string);
        }
        let stripped = strip_parentheticals(raw);
        if stripped.is_empty() {
            normalized.map(str::to_string)
        } else {
            Some(normalize_for_matching(&stripped))
        }
    };
    let first = strip(raw_team1, norm_team1);
    let second = strip(raw_team2, norm_team2);
    let changed = first.as_deref() != norm_team1 || second.as_deref() != norm_team2;
    (first, second, changed)
}

fn prepare_clean_fallback(
    raw_team1: Option<&str>,
    raw_team2: Option<&str>,
    norm_team1: Option<&str>,
    norm_team2: Option<&str>,
) -> (Option<String>, Option<String>, bool) {
    let feed_nouns = ["feed", "broadcast", "call", "commentary", "stream"];
    let clean2 = |raw: Option<&str>, normalized: Option<&str>| -> Option<String> {
        let mut value = normalized.map(str::to_string)?;
        if let Some(raw) = raw {
            for separator in [" - ", " \u{2013} ", " \u{2014} "] {
                if let Some((head, _)) = raw.split_once(separator) {
                    let head = normalize_for_matching(head.trim());
                    if !head.is_empty() {
                        value = head;
                        break;
                    }
                }
            }
        }
        let tokens: Vec<String> = value.split_whitespace().map(str::to_string).collect();
        if tokens.len() > 1 && feed_nouns.contains(&tokens[tokens.len() - 1].as_str()) {
            value = tokens[..tokens.len() - 1].join(" ");
        }
        Some(value)
    };
    let clean1 = |raw: Option<&str>, normalized: Option<&str>| -> Option<String> {
        if let Some(raw) = raw {
            for separator in [" - ", " \u{2013} ", " \u{2014} "] {
                if raw.contains(separator) {
                    if let Some((_, tail)) = raw.rsplit_once(separator) {
                        let tail = normalize_for_matching(tail.trim());
                        if !tail.is_empty() {
                            return Some(tail);
                        }
                    }
                }
            }
        }
        normalized.map(str::to_string)
    };
    let first = clean1(raw_team1, norm_team1);
    let second = clean2(raw_team2, norm_team2);
    let changed = first.as_deref() != norm_team1 || second.as_deref() != norm_team2;
    (first, second, changed)
}

fn prepare_pipe_fallback(
    raw_team1: Option<&str>,
    raw_team2: Option<&str>,
    norm_team1: Option<&str>,
    norm_team2: Option<&str>,
) -> (Option<String>, Option<String>, bool) {
    let trim = |raw: Option<&str>, normalized: Option<&str>| -> Option<String> {
        let raw = raw?;
        if raw.contains('|') {
            Some(normalize_for_matching(&leading_pipe_segment(raw)))
        } else {
            normalized.map(str::to_string)
        }
    };
    let first = trim(raw_team1, norm_team1);
    let second = trim(raw_team2, norm_team2);
    let changed = first.as_deref() != norm_team1 || second.as_deref() != norm_team2;
    (first, second, changed)
}

fn is_better_rank(
    candidate: &Rank,
    best: &Rank,
    has_date_validation: bool,
    states_venue: bool,
    has_time: bool,
    anchored: bool,
    dateless_tolerance: i64,
) -> bool {
    if candidate.score > best.score {
        return true;
    }
    if candidate.score != best.score {
        return false;
    }
    if candidate.exact_sides != best.exact_sides {
        return candidate.exact_sides > best.exact_sides;
    }
    if candidate.stream_date_distance != best.stream_date_distance {
        return candidate.stream_date_distance < best.stream_date_distance;
    }
    if anchored {
        if candidate.anchor_distance != best.anchor_distance {
            return candidate.anchor_distance < best.anchor_distance;
        }
        return candidate.away_home_orientation && !best.away_home_orientation;
    }
    if !has_date_validation
        && has_time
        && (candidate.time_distance <= dateless_tolerance) == (best.time_distance <= dateless_tolerance)
    {
        let candidate_key = (
            states_venue && candidate.away_home_orientation,
            candidate.is_future,
            -candidate.date_distance,
            -candidate.time_distance,
            candidate.away_home_orientation,
        );
        let best_key = (
            states_venue && best.away_home_orientation,
            best.is_future,
            -best.date_distance,
            -best.time_distance,
            best.away_home_orientation,
        );
        return candidate_key > best_key;
    }
    if candidate.time_distance < best.time_distance {
        return true;
    }
    if candidate.time_distance == best.time_distance {
        if candidate.is_future && !best.is_future {
            return true;
        }
        if candidate.is_future == best.is_future {
            if candidate.date_distance < best.date_distance {
                return true;
            }
            if candidate.date_distance == best.date_distance {
                return candidate.away_home_orientation && !best.away_home_orientation;
            }
        }
    }
    false
}

// =============================================================================
// ALL-STAR
// =============================================================================

/// The token that marks an All-Star pseudo-team.
fn all_star_pattern() -> Option<&'static fancy_regex::Regex> {
    static PATTERN: std::sync::OnceLock<Option<fancy_regex::Regex>> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| fancy_regex::RegexBuilder::new(r"\ball[\s\-]?stars?\b").case_insensitive(true).build().ok())
        .as_ref()
}

/// Whether both competitors are All-Star squads.
///
/// The provider names both sides of an All-Star game with an "All-Star(s)"
/// token. Requiring it on both sides is a precise, name-agnostic signal that
/// survives the yearly change of opponent and does not misfire on a regular
/// game against an all-star-branded club.
#[must_use]
pub fn is_all_star_event(event: &Event) -> bool {
    let Some(pattern) = all_star_pattern() else { return false };
    pattern.is_match(&event.home.name).unwrap_or(false) && pattern.is_match(&event.away.name).unwrap_or(false)
}

/// Matches an All-Star stream to its league's All-Star event.
///
/// The classification always carries a league hint, which narrows the search to
/// the enabled leagues it names. Candidates are the events within two days of
/// the target day whose both sides are All-Star squads. A guide programme's
/// instant gates the candidates to the occurrence airing near it.
#[must_use]
pub fn match_all_star(
    classified: &ClassifiedStream,
    enabled_leagues: &[String],
    target_date: NaiveDate,
    events_by_league: &BTreeMap<String, Vec<Event>>,
    user_tz: Tz,
    anchor_unix: Option<i64>,
) -> Vec<MatchOutcome> {
    let stream_name = &classified.normalized.original;
    if classified.category != StreamCategory::AllStar {
        return vec![MatchOutcome::filtered(FilteredReason::NotEvent).with_stream_name(stream_name)];
    }
    let hint_leagues: Vec<String> =
        classified.league_hint.as_ref().map(|hint| hint.iter().map(str::to_string).collect()).unwrap_or_default();
    let leagues_to_search: Vec<String> = hint_leagues
        .iter()
        .filter(|league| enabled_leagues.iter().any(|enabled| enabled == *league))
        .cloned()
        .collect();
    if leagues_to_search.is_empty() {
        let display = if hint_leagues.is_empty() { "?".to_string() } else { hint_leagues.join(", ") };
        return vec![MatchOutcome::filtered(FilteredReason::LeagueNotIncluded)
            .with_stream_name(stream_name)
            .with_detail(&format!("League '{display}' not in enabled leagues"))];
    }

    const WINDOW_DAYS: i64 = 2;
    let window_start = crate::time::shift(target_date, -WINDOW_DAYS);
    let window_end = crate::time::shift(target_date, WINDOW_DAYS);
    let (Some(window_start), Some(window_end)) = (window_start, window_end) else {
        return vec![MatchOutcome::failed(FailedReason::NoEventFound)
            .with_stream_name(stream_name)
            .with_detail(&format!("No All-Star event in window ±{WINDOW_DAYS}d for {target_date}"))];
    };

    let mut outcomes = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for league in &leagues_to_search {
        let Some(events) = events_by_league.get(league) else { continue };
        for event in events {
            if seen.contains(&event.id) {
                continue;
            }
            let Some(date) = crate::time::local_date(&user_tz, event.start_unix) else { continue };
            if date < window_start || date > window_end {
                continue;
            }
            if !is_all_star_event(event) {
                continue;
            }
            if let Some(anchor_unix) = anchor_unix {
                if event.start_unix.abs_diff(anchor_unix) > u64::try_from(ANCHOR_MATCH_TOLERANCE_SECONDS).unwrap_or(0) {
                    continue;
                }
            }
            seen.insert(event.id.clone());
            outcomes.push(
                MatchOutcome::matched(MatchMethod::Fuzzy, event.clone())
                    .with_detected_league(league)
                    .with_stream_name(stream_name),
            );
        }
    }

    if outcomes.is_empty() {
        return vec![MatchOutcome::failed(FailedReason::NoEventFound)
            .with_stream_name(stream_name)
            .with_detail(&format!("No All-Star event in window ±{WINDOW_DAYS}d for {target_date}"))];
    }
    outcomes
}
