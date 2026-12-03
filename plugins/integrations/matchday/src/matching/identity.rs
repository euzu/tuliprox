//! Team identity resolution: which real teams a stream side can name, and in
//! which leagues those teams play.
//!
//! String scoring compares text. Two teams from the same city share the least
//! informative half of their names, so "Tampa Bay Lightning" and "Tampa Bay
//! Rays" score 78 against each other and an NHL stream can land on an MLB
//! channel. This index answers the prior question — *do these two teams
//! actually play each other?* — and it answers it in one direction only:
//!
//! * It **vetoes**. A side that resolves only to NHL teams cannot fill a slot
//!   in an MLB fixture, however well the strings score.
//! * It never **selects**. Resolution is a strong negative signal and a weak
//!   positive one, so the verdict may say "contradicted" and otherwise defers
//!   to the scoring ladder. Nothing here can create a match.
//!
//! Ties are kept, never collapsed: "SF Giants" and "NY Giants" both produce a
//! four-way tie at 80.0, and only the set of leagues those identities span
//! matters.
//!
//! The same tables also refine an extracted stream side to the longest run of
//! tokens that is a known team surface, so provider junk around the name never
//! reaches the scorer.

use crate::matching::{constants, fuzz::token_set_ratio, normalizer::normalize_text};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// A name must reach this score to be a plausible identity at all.
pub const RESOLVE_FLOOR: f64 = 78.0;

/// Everything within this many points of the best hit is kept as a co-candidate.
pub const RESOLVE_MARGIN: f64 = 8.0;

/// How many fuzzy hits are pulled before the margin filter runs.
const EXTRACT_LIMIT: usize = 25;

/// A cached surface that is a strict token subset of the query scores 100 for
/// free; it must also account for most of the query's characters.
const SUBSET_COVERAGE_MIN: f64 = 0.55;

/// No cached surface is longer than this many tokens, and it bounds the
/// per-side refinement lookups.
pub const MAX_SPAN_TOKENS: usize = 4;

/// Club-form suffixes and video-quality words carry no identity.
const NON_DISCRIMINATING: [&str; 16] =
    ["fc", "cf", "sc", "afc", "ac", "as", "ss", "cd", "sv", "fk", "bk", "if", "ff", "hc", "uhd", "fhd"];

/// A real team, as the provider's team list knows it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TeamIdentity {
    pub name: String,
    pub league: String,
    pub sport: String,
}

/// A pairing that could physically happen: two teams sharing a league.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fixture {
    pub league: String,
    pub sport: String,
}

/// Who a stream side might be.
///
/// `exact` means the text matched a cached surface form, or a known alias that
/// lands on one, outright. Only exact resolutions are trusted enough to carry
/// the disjoint-league rejection; fuzzy resolution is a weak selector and a
/// misread there must not veto a real match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    pub identities: Vec<TeamIdentity>,
    pub exact: bool,
}

impl Resolution {
    /// Whether any team was found at all.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.identities.is_empty() }

    /// The leagues the found teams play in.
    #[must_use]
    pub fn leagues(&self) -> BTreeSet<String> {
        self.identities.iter().map(|identity| identity.league.clone()).collect()
    }
}

/// Whether identities can support a candidate event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureVerdict {
    /// The event's league is a plausible reading of the stream.
    Supported,
    /// The stream names real teams, and none of them play in this league. The
    /// only verdict that rejects.
    Contradicted,
    /// Resolution was empty or one-sided: defer to fuzzy scoring.
    Unknown,
}

/// One row of the provider's team list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRow {
    pub name: String,
    pub short_name: Option<String>,
    pub abbreviation: Option<String>,
    pub league: String,
    pub sport: String,
}

impl TeamRow {
    #[must_use]
    pub fn new(name: &str, short_name: Option<&str>, abbreviation: Option<&str>, league: &str, sport: &str) -> Self {
        Self {
            name: name.to_string(),
            short_name: short_name.map(str::to_string),
            abbreviation: abbreviation.map(str::to_string),
            league: league.to_string(),
            sport: sport.to_string(),
        }
    }
}

/// A team learned from a real event rather than from the team list.
///
/// The provider's team list lags new programs and renames its rows, while an
/// event that names both sides in a league is the better evidence that they
/// play in that league.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaughtTeam {
    pub name: String,
    pub short_name: Option<String>,
    pub abbreviation: Option<String>,
    pub location: Option<String>,
    pub league: String,
    pub sport: String,
}

/// Surfaces only the caller knows, such as user aliases: canonical token key
/// to the canonical names the alias stands for.
#[derive(Debug, Clone, Default)]
pub struct ExtraSurfaces(pub BTreeMap<Vec<String>, Vec<String>>);

/// Which end of a side the team sits nearest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    /// The side before a separator: the team is at its end.
    End,
    /// The side after a separator: the team is at its start.
    Start,
}

/// Surfaces a caller supplies to [`TeamIdentityIndex::refine_side`].
///
/// The index is shared and holds no per-caller rows; a caller that knows more
/// surfaces (user aliases, for example) implements this trait for its own
/// table.
pub trait TeamNameLookup {
    /// The canonical names a token run names, if the caller knows this run.
    fn extra_surfaces(&self, span: &[String]) -> Option<&[String]>;
}

impl TeamNameLookup for () {
    fn extra_surfaces(&self, _span: &[String]) -> Option<&[String]> { None }
}

impl TeamNameLookup for ExtraSurfaces {
    fn extra_surfaces(&self, span: &[String]) -> Option<&[String]> { self.0.get(span).map(Vec::as_slice) }
}

fn canon_span(tokens: &[String]) -> Vec<String> {
    tokens.iter().map(|token| if token == "st" { "state".to_string() } else { token.clone() }).collect()
}

/// The key [`TeamIdentityIndex::refine_side`] looks a run of tokens up under.
#[must_use]
pub fn span_key(text: &str) -> Vec<String> {
    canon_span(&normalize_text(text).split_whitespace().map(str::to_string).collect::<Vec<_>>())
}

fn initialism(tokens: &[String]) -> String { tokens.iter().filter_map(|token| token.chars().next()).collect() }

fn is_short_code(normalized: &str) -> bool {
    normalized.chars().count() <= constants::SHORT_CODE_MAX_LEN && !normalized.contains(' ')
}

fn is_discriminating(token: &str) -> bool {
    let mut chars = token.chars();
    let digits: String = chars.by_ref().take_while(char::is_ascii_digit).collect();
    let rest: String = chars.collect();
    let resolution_tag = (3..=4).contains(&digits.len())
        && digits.chars().all(|character| character.is_ascii_digit())
        && (rest == "p" || rest == "i");
    token.chars().count() > 2 && !NON_DISCRIMINATING.contains(&token) && !resolution_tag
}

/// Do both sides carry meaningful residual tokens that disagree?
///
/// When two names overlap but each keeps words the other lacks, that residual
/// is the discriminator: "tampa bay lightning" and "tampa bay rays" share only
/// the city, and the words that tell them apart disagree. When one side is a
/// pure subset of the other there is no contradiction.
#[must_use]
pub fn residual_contradicts(stream_norm: &str, team_norm: &str) -> bool {
    let stream: HashSet<&str> = stream_norm.split_whitespace().collect();
    let team: HashSet<&str> = team_norm.split_whitespace().collect();
    let shared: HashSet<&str> = stream.intersection(&team).copied().collect();
    if shared.is_empty() {
        return false;
    }
    let stream_residual: BTreeSet<&str> =
        stream.difference(&shared).copied().filter(|token| is_discriminating(token)).collect();
    let team_residual: BTreeSet<&str> =
        team.difference(&shared).copied().filter(|token| is_discriminating(token)).collect();
    if stream_residual.is_empty() || team_residual.is_empty() {
        return false;
    }
    stream_residual.is_disjoint(&team_residual)
}

fn dedup_preserving(identities: Vec<TeamIdentity>) -> Vec<TeamIdentity> {
    let mut seen = HashSet::new();
    identities.into_iter().filter(|identity| seen.insert(identity.clone())).collect()
}

/// Resolves stream-side text to the real teams bearing that name.
#[derive(Debug, Clone)]
pub struct TeamIdentityIndex {
    /// One entry per (surface form, identity), parallel to `surfaces`.
    identities: Vec<TeamIdentity>,
    surfaces: Vec<String>,
    /// Abbreviation -> identities.
    by_abbrev: BTreeMap<String, Vec<TeamIdentity>>,
    /// A full name -> identities.
    exact: BTreeMap<String, Vec<TeamIdentity>>,
    /// Partial readings: short names, bare city prefixes, and leading runs.
    partial: BTreeMap<String, Vec<TeamIdentity>>,
    known_leagues: BTreeSet<String>,
    /// Alias token run -> canonical normalized name.
    alias_tokens: Vec<(Vec<String>, String)>,
    /// Competition, sport and conference labels, as canonical token runs.
    labels: BTreeSet<Vec<String>>,
    /// Every known surface as a canonical token run -> the teams it names.
    spans: BTreeMap<Vec<String>, Vec<TeamIdentity>>,
    /// Identity -> the abbreviations it answers to.
    abbrevs_of: BTreeMap<TeamIdentity, BTreeSet<String>>,
    /// What `learn` has already been told.
    learned: HashSet<TaughtTeam>,
}

impl TeamIdentityIndex {
    /// Builds the index from the provider's team list and a set of league,
    /// sport and conference labels.
    #[must_use]
    pub fn new(rows: &[TeamRow], labels: &[String]) -> Self {
        let mut index = Self {
            identities: Vec::new(),
            surfaces: Vec::new(),
            by_abbrev: BTreeMap::new(),
            exact: BTreeMap::new(),
            partial: BTreeMap::new(),
            known_leagues: BTreeSet::new(),
            alias_tokens: Vec::new(),
            labels: BTreeSet::new(),
            spans: BTreeMap::new(),
            abbrevs_of: BTreeMap::new(),
            learned: HashSet::new(),
        };
        for row in rows {
            index.known_leagues.insert(row.league.clone());
            index.register(&row.name, row.short_name.as_deref(), row.abbreviation.as_deref(), &row.league, &row.sport);
        }
        for (alias, canonical) in constants::team_aliases() {
            let key = normalize_text(alias);
            if key.is_empty() {
                continue;
            }
            index.alias_tokens.push((key.split_whitespace().map(str::to_string).collect(), normalize_text(canonical)));
        }
        for label in labels {
            let tokens: Vec<String> = normalize_text(label).split_whitespace().map(str::to_string).collect();
            if !tokens.is_empty() {
                index.labels.insert(canon_span(&tokens));
            }
        }
        index.rebuild_spans();
        index
    }

    /// The number of surface entries.
    #[must_use]
    pub fn len(&self) -> usize { self.identities.len() }

    /// Whether the index holds no teams at all.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.identities.is_empty() }

    /// Does the team list hold any team of this league?
    ///
    /// A veto is a statement about who plays in a league; the index can only
    /// make it for leagues it has seen. A custom league, a provider that
    /// failed to seed, or a league added since the last refresh must not be
    /// refused every stream.
    #[must_use]
    pub fn knows_league(&self, league: &str) -> bool { self.known_leagues.contains(league) }

    fn register(
        &mut self,
        name: &str,
        short_name: Option<&str>,
        abbreviation: Option<&str>,
        league: &str,
        sport: &str,
    ) {
        let identity = TeamIdentity { name: name.to_string(), league: league.to_string(), sport: sport.to_string() };
        let name_norm = normalize_text(name);
        let short_norm = short_name.map(normalize_text).unwrap_or_default();
        let mut forms: BTreeSet<&str> = BTreeSet::new();
        if !name_norm.is_empty() {
            forms.insert(name_norm.as_str());
        }
        if !short_norm.is_empty() {
            forms.insert(short_norm.as_str());
        }
        for form in forms {
            self.identities.push(identity.clone());
            self.surfaces.push(form.to_string());
        }
        if !name_norm.is_empty() {
            self.exact.entry(name_norm.clone()).or_default().push(identity.clone());
        }
        if !short_norm.is_empty() && short_norm != name_norm {
            self.partial.entry(short_norm.clone()).or_default().push(identity.clone());
            let name_tokens: Vec<&str> = name_norm.split_whitespace().collect();
            let short_tokens: Vec<&str> = short_norm.split_whitespace().collect();
            if short_tokens.len() < name_tokens.len() {
                let split = name_tokens.len() - short_tokens.len();
                if name_tokens.get(split..) == Some(short_tokens.as_slice()) {
                    let prefix = name_tokens.get(..split).map(|tokens| tokens.join(" ")).unwrap_or_default();
                    if !prefix.is_empty() {
                        self.partial.entry(prefix).or_default().push(identity.clone());
                    }
                }
            }
        }
        let full_tokens: Vec<&str> = name_norm.split_whitespace().collect();
        for cut in (2..full_tokens.len()).rev() {
            let Some(prefix_tokens) = full_tokens.get(..cut) else { continue };
            let prefix = prefix_tokens.join(" ");
            if prefix != short_norm {
                self.partial.entry(prefix).or_default().push(identity.clone());
            }
        }
        if let Some(abbreviation) = abbreviation {
            let code = normalize_text(abbreviation);
            if !code.is_empty() {
                self.by_abbrev.entry(code.clone()).or_default().push(identity.clone());
                self.abbrevs_of.entry(identity).or_default().insert(code);
            }
        }
    }

    fn rebuild_spans(&mut self) {
        let mut spans: BTreeMap<Vec<String>, Vec<TeamIdentity>> = BTreeMap::new();
        for table in [&self.exact, &self.partial] {
            for (key, identities) in table {
                let tokens: Vec<String> = key.split_whitespace().map(str::to_string).collect();
                spans.entry(canon_span(&tokens)).or_default().extend(identities.iter().cloned());
            }
        }
        for (key_tokens, canonical) in &self.alias_tokens {
            let identities = self.exact.get(canonical).or_else(|| self.partial.get(canonical));
            if let Some(identities) = identities {
                spans.entry(canon_span(key_tokens)).or_default().extend(identities.iter().cloned());
            }
        }
        self.spans = spans
            .into_iter()
            .filter(|(key, _)| key.len() <= MAX_SPAN_TOKENS)
            .map(|(key, identities)| (key, dedup_preserving(identities)))
            .collect();
    }

    /// Teaches the index teams drawn from real events.
    ///
    /// Returns the teams that changed the index. Calling it with the same teams
    /// again is a no-op. Every taught fact only widens an identity set, so it
    /// can withdraw a veto but never manufacture one.
    pub fn learn(&mut self, teams: &[TaughtTeam]) -> Vec<TaughtTeam> {
        let mut changed = Vec::new();
        for team in teams {
            if !self.learned.insert(team.clone()) {
                continue;
            }
            let name_norm = normalize_text(&team.name);
            if name_norm.is_empty() || team.league.is_empty() {
                continue;
            }
            let identity =
                TeamIdentity { name: team.name.clone(), league: team.league.clone(), sport: team.sport.clone() };
            let short_norm = team.short_name.as_deref().map(normalize_text).unwrap_or_default();
            let code = team.abbreviation.as_deref().map(normalize_text).unwrap_or_default();
            let mut location = team.location.as_deref().map(normalize_text).unwrap_or_default();
            if location == name_norm {
                location.clear();
            }
            let new_names = !self.exact.get(&name_norm).is_some_and(|hits| hits.contains(&identity))
                || (!short_norm.is_empty()
                    && short_norm != name_norm
                    && !self.partial.get(&short_norm).is_some_and(|hits| hits.contains(&identity)));
            let new_code = !code.is_empty() && !self.by_abbrev.get(&code).is_some_and(|hits| hits.contains(&identity));
            let new_location =
                !location.is_empty() && !self.partial.get(&location).is_some_and(|hits| hits.contains(&identity));
            if !(new_names || new_code || new_location) {
                continue;
            }
            if new_names {
                self.register(&team.name, team.short_name.as_deref(), None, &team.league, &team.sport);
            }
            if new_code {
                self.by_abbrev.entry(code.clone()).or_default().push(identity.clone());
                self.abbrevs_of.entry(identity.clone()).or_default().insert(code.clone());
            }
            if new_location {
                self.partial.entry(location).or_default().push(identity);
            }
            changed.push(team.clone());
        }
        if !changed.is_empty() {
            self.rebuild_spans();
        }
        changed
    }

    /// Every team this text plausibly names. Ties are kept.
    #[must_use]
    pub fn resolve(&self, text: Option<&str>) -> Resolution {
        let Some(text) = text else { return Resolution::default() };
        let norm = normalize_text(text);
        if norm.is_empty() {
            return Resolution::default();
        }
        self.resolve_normalized(&norm)
    }

    fn alias_variants(&self, norm: &str) -> Vec<String> {
        let tokens: Vec<&str> = norm.split_whitespace().collect();
        let mut variants = Vec::new();
        for (key_tokens, canonical) in &self.alias_tokens {
            let length = key_tokens.len();
            if length == 0 || tokens.len() < length {
                continue;
            }
            for start in 0..=(tokens.len() - length) {
                let Some(run) = tokens.get(start..start + length) else { continue };
                if run.iter().copied().eq(key_tokens.iter().map(String::as_str)) {
                    let mut replaced: Vec<String> =
                        tokens.get(..start).unwrap_or(&[]).iter().map(|token| (*token).to_string()).collect();
                    replaced.extend(canonical.split_whitespace().map(str::to_string));
                    replaced
                        .extend(tokens.get(start + length..).unwrap_or(&[]).iter().map(|token| (*token).to_string()));
                    let mut seen = HashSet::new();
                    variants.push(
                        replaced.into_iter().filter(|token| seen.insert(token.clone())).collect::<Vec<_>>().join(" "),
                    );
                }
            }
        }
        variants
    }

    fn resolve_normalized(&self, norm: &str) -> Resolution {
        // A short code reads by abbreviation equality: token-set scoring gives a
        // spurious 100 whenever a code is a literal word of an unrelated name.
        if is_short_code(norm) {
            let mut hits = Vec::new();
            hits.extend(self.by_abbrev.get(norm).cloned().unwrap_or_default());
            hits.extend(self.exact.get(norm).cloned().unwrap_or_default());
            hits.extend(self.partial.get(norm).cloned().unwrap_or_default());
            return Resolution { identities: dedup_preserving(hits), exact: false };
        }

        if let Some(hits) = self.exact.get(norm) {
            let mut hits = hits.clone();
            hits.extend(self.partial.get(norm).cloned().unwrap_or_default());
            hits.extend(self.by_abbrev.get(norm).cloned().unwrap_or_default());
            for variant in self.alias_variants(norm) {
                if variant != norm {
                    hits.extend(self.exact.get(&variant).cloned().unwrap_or_default());
                }
            }
            return Resolution { identities: dedup_preserving(hits), exact: true };
        }

        let partial = self.partial.get(norm).cloned().unwrap_or_default();
        for variant in self.alias_variants(norm) {
            if let Some(exact) = self.exact.get(&variant) {
                let mut hits = exact.clone();
                hits.extend(partial.iter().cloned());
                return Resolution { identities: dedup_preserving(hits), exact: partial.is_empty() };
            }
        }

        if !partial.is_empty() {
            let mut hits = partial;
            hits.extend(self.by_abbrev.get(norm).cloned().unwrap_or_default());
            return Resolution { identities: dedup_preserving(hits), exact: false };
        }

        self.resolve_fuzzily(norm)
    }

    fn resolve_fuzzily(&self, norm: &str) -> Resolution {
        let mut scored: Vec<(f64, usize)> = self
            .surfaces
            .iter()
            .enumerate()
            .filter_map(|(position, surface)| {
                let score = token_set_ratio(norm, surface);
                (score >= RESOLVE_FLOOR).then_some((score, position))
            })
            .collect();
        scored.sort_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
        scored.truncate(EXTRACT_LIMIT);
        let Some(best) = scored.first().map(|(score, _)| *score) else {
            return Resolution::default();
        };
        let query_tokens: HashSet<&str> = norm.split_whitespace().collect();
        let mut keep = Vec::new();
        for (score, position) in scored {
            if score < best - RESOLVE_MARGIN {
                break;
            }
            let surface = &self.surfaces[position];
            if residual_contradicts(norm, surface) {
                continue;
            }
            let surface_tokens: HashSet<&str> = surface.split_whitespace().collect();
            if surface_tokens.is_subset(&query_tokens) && surface_tokens.len() < query_tokens.len() {
                let coverage = surface.chars().count() as f64 / norm.chars().count().max(1) as f64;
                if coverage < SUBSET_COVERAGE_MIN {
                    continue;
                }
            }
            keep.push(self.identities[position].clone());
        }
        Resolution { identities: dedup_preserving(keep), exact: false }
    }

    fn code_identities(&self, raw_token: &str, norm_token: &str) -> Vec<TeamIdentity> {
        let is_code = raw_token.chars().all(char::is_alphabetic)
            && raw_token == raw_token.to_uppercase()
            && (2..=5).contains(&raw_token.chars().count());
        if !is_code {
            return Vec::new();
        }
        self.by_abbrev.get(norm_token).cloned().unwrap_or_default()
    }

    fn claims_remainder(
        &self,
        remainder: &BTreeSet<String>,
        span_tokens: &BTreeSet<String>,
        identities: &[TeamIdentity],
    ) -> bool {
        if remainder.is_empty() {
            return false;
        }
        if remainder.iter().any(|token| NON_DISCRIMINATING.contains(&token.as_str())) {
            return true;
        }
        for identity in identities {
            let name_tokens: Vec<String> =
                normalize_text(&identity.name).split_whitespace().map(str::to_string).collect();
            let mut allowed: BTreeSet<String> = name_tokens.iter().cloned().collect();
            allowed.insert(initialism(&name_tokens));
            let outside: Vec<String> =
                name_tokens.iter().filter(|token| !span_tokens.contains(*token)).cloned().collect();
            allowed.insert(initialism(&outside));
            if let Some(abbreviations) = self.abbrevs_of.get(identity) {
                allowed.extend(abbreviations.iter().cloned());
            }
            if remainder.iter().any(|token| allowed.contains(token)) {
                return true;
            }
        }
        false
    }

    fn bounded(&self, outward: &[&str], junk: &BTreeSet<String>) -> bool {
        let mut run: Vec<&str> = Vec::new();
        for token in outward {
            if token.chars().all(char::is_alphabetic) && !token.is_empty() {
                run.push(token);
            } else {
                break;
            }
        }
        if run.is_empty() {
            return true;
        }
        let words: Vec<String> = run
            .iter()
            .flat_map(|token| normalize_text(token).split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .collect();
        if !junk.is_empty() && words.iter().all(|word| junk.contains(word)) {
            return true;
        }
        let canonical = canon_span(&words);
        if self.labels.contains(&canonical) {
            return true;
        }
        let reversed: Vec<String> = canonical.iter().rev().cloned().collect();
        self.labels.contains(&reversed)
    }

    /// The slice of `side` that names a team, or `None` to leave it alone.
    ///
    /// Finds the longest run of tokens that is a known surface — ties go to the
    /// run nearest `anchor` — and returns that run verbatim from the original
    /// text, provided no team the run could name has a claim on any token
    /// outside it, and the stripped remainder is separated by a real boundary.
    #[must_use]
    pub fn refine_side(
        &self,
        side: &str,
        anchor: Anchor,
        junk: &BTreeSet<String>,
        lookup: &dyn TeamNameLookup,
    ) -> Option<String> {
        let raw_tokens: Vec<&str> = side.split_whitespace().collect();
        if raw_tokens.len() < 2 {
            return None;
        }
        let mut norm: Vec<String> = Vec::new();
        let mut owner: Vec<usize> = Vec::new();
        for (index, token) in raw_tokens.iter().enumerate() {
            for piece in normalize_text(token).split_whitespace() {
                norm.push(piece.to_string());
                owner.push(index);
            }
        }
        let total = norm.len();
        if total < 2 {
            return None;
        }
        let canon = canon_span(&norm);
        let mut best: Option<(usize, usize, usize, Vec<TeamIdentity>)> = None;
        for length in (1..=MAX_SPAN_TOKENS.min(total)).rev() {
            for start in 0..=(total - length) {
                let Some(key) = canon.get(start..start + length) else { continue };
                let mut identities = self.spans.get(key).cloned().unwrap_or_default();
                if identities.is_empty() && length == 1 {
                    if let (Some(raw), Some(normalized)) =
                        (owner.get(start).and_then(|owner| raw_tokens.get(*owner)), norm.get(start))
                    {
                        identities = self.code_identities(raw, normalized);
                    }
                }
                if identities.is_empty() {
                    let Some(names) = lookup.extra_surfaces(key) else { continue };
                    let mut resolved = Vec::new();
                    for name in names {
                        resolved.extend(self.resolve(Some(name)).identities);
                    }
                    identities = dedup_preserving(resolved);
                }
                if identities.is_empty() {
                    continue;
                }
                let distance = match anchor {
                    Anchor::End => total - (start + length),
                    Anchor::Start => start,
                };
                let better = match &best {
                    None => true,
                    Some((best_length, best_distance, _, _)) => {
                        length > *best_length || (length == *best_length && distance < *best_distance)
                    }
                };
                if better {
                    best = Some((length, distance, start, identities));
                }
            }
            if best.is_some() {
                break;
            }
        }
        let (length, _, start, identities) = best?;
        if length == total {
            return None;
        }
        let span_tokens: BTreeSet<String> = norm.get(start..start + length)?.iter().cloned().collect();
        let remainder: BTreeSet<String> = norm
            .get(..start)?
            .iter()
            .chain(norm.get(start + length..)?.iter())
            .filter(|token| !span_tokens.contains(*token))
            .cloned()
            .collect();
        if self.claims_remainder(&remainder, &span_tokens, &identities) {
            return None;
        }
        let low = *owner.get(start)?;
        let high = *owner.get(start + length - 1)?;
        let before: Vec<&str> = raw_tokens.get(..low)?.iter().rev().copied().collect();
        if !self.bounded(&before, junk) || !self.bounded(raw_tokens.get(high + 1..)?, junk) {
            return None;
        }
        raw_tokens.get(low..=high).map(|run| run.join(" "))
    }

    /// Leagues in which both sides name a real team, i.e. where a fixture could
    /// be played.
    #[must_use]
    pub fn candidate_fixtures(&self, side_a: Option<&str>, side_b: Option<&str>) -> Vec<Fixture> {
        let a = self.resolve(side_a);
        let b = self.resolve(side_b);
        if a.is_empty() || b.is_empty() {
            return Vec::new();
        }
        let leagues_b = b.leagues();
        let fixtures: BTreeSet<Fixture> = a
            .identities
            .iter()
            .filter(|identity| leagues_b.contains(&identity.league))
            .map(|identity| Fixture { league: identity.league.clone(), sport: identity.sport.clone() })
            .collect();
        fixtures.into_iter().collect()
    }

    /// Leagues where these two sides could actually meet, or `None` when
    /// identity resolution has nothing to say.
    ///
    /// An empty set is a real answer: both sides named real teams that share no
    /// league anywhere.
    #[must_use]
    pub fn fixture_leagues(&self, side_a: Option<&str>, side_b: Option<&str>) -> Option<BTreeSet<String>> {
        let fixtures = self.candidate_fixtures(side_a, side_b);
        if !fixtures.is_empty() {
            return Some(fixtures.into_iter().map(|fixture| fixture.league).collect());
        }
        let a = self.resolve(side_a);
        let b = self.resolve(side_b);
        if !a.is_empty() && !b.is_empty() && a.exact && b.exact {
            return Some(BTreeSet::new());
        }
        None
    }

    /// Can `event_league` be a correct reading of these two stream sides?
    #[must_use]
    pub fn verdict(&self, side_a: Option<&str>, side_b: Option<&str>, event_league: &str) -> FixtureVerdict {
        match self.fixture_leagues(side_a, side_b) {
            None => FixtureVerdict::Unknown,
            Some(leagues) if leagues.contains(event_league) => FixtureVerdict::Supported,
            Some(_) => FixtureVerdict::Contradicted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{residual_contradicts, span_key, Anchor, FixtureVerdict, TeamIdentityIndex, TeamNameLookup, TeamRow};

    const CACHED: [(&str, &str, &str, &str, &str); 46] = [
        ("Howard Bison", "Howard", "HOW", "college-football", "football"),
        ("Indiana Hoosiers", "Indiana", "IU", "college-football", "football"),
        ("Michigan Wolverines", "Michigan", "MICH", "college-football", "football"),
        ("Oklahoma Sooners", "Oklahoma", "OU", "college-football", "football"),
        ("Washington State Cougars", "Washington State", "WSU", "college-football", "football"),
        ("Kansas State Wildcats", "Kansas State", "KSU", "college-football", "football"),
        ("Michigan State Spartans", "Michigan State", "MSU", "college-football", "football"),
        ("Eastern Michigan Eagles", "Eastern Michigan", "EMU", "college-football", "football"),
        ("Nebraska Cornhuskers", "Nebraska", "NEB", "college-football", "football"),
        ("Bowling Green Falcons", "Bowling Green", "BGSU", "college-football", "football"),
        ("Wisconsin Badgers", "Wisconsin", "WIS", "college-football", "football"),
        ("Western Illinois Leathernecks", "Western Illinois", "WIU", "college-football", "football"),
        ("Texas Tech Red Raiders", "Texas Tech", "TTU", "college-football", "football"),
        ("Oregon State Beavers", "Oregon State", "ORST", "college-football", "football"),
        ("Ohio State Buckeyes", "Ohio State", "OSU", "college-football", "football"),
        ("Ohio Bobcats", "Ohio", "OHIO", "college-football", "football"),
        ("Toledo Rockets", "Toledo", "TOL", "college-football", "football"),
        ("Central Connecticut Blue Devils", "Central Connecticut", "CCSU", "college-football", "football"),
        ("Alcorn State Braves", "Alcorn State", "ALCN", "college-football", "football"),
        ("Arkansas-Pine Bluff Golden Lions", "Arkansas-Pine Bluff", "UAPB", "college-football", "football"),
        ("Iowa Hawkeyes", "Iowa", "IOWA", "college-football", "football"),
        ("Albany Great Danes", "Albany", "ALB", "college-football", "football"),
        ("Army Black Knights", "Army", "ARMY", "college-football", "football"),
        ("Navy Midshipmen", "Navy", "NAVY", "college-football", "football"),
        ("Notre Dame Fighting Irish", "Notre Dame", "ND", "college-football", "football"),
        ("Miami (OH) RedHawks", "Miami (OH)", "M-OH", "college-football", "football"),
        ("West Bromwich Albion", "West Brom", "WBA", "eng.2", "soccer"),
        ("Derby County", "Derby", "DER", "eng.2", "soccer"),
        ("FC Dallas", "FC Dallas", "DAL", "usa.1", "soccer"),
        ("St. Louis City SC", "St. Louis City", "STL", "usa.1", "soccer"),
        ("St. Louis Blues", "St. Louis", "STL", "nhl", "hockey"),
        ("Dallas Cowboys", "Dallas", "DAL", "nfl", "football"),
        ("New York Giants", "Giants", "NYG", "nfl", "football"),
        ("San Francisco Giants", "Giants", "SF", "mlb", "baseball"),
        ("Arizona Diamondbacks", "D-backs", "ARI", "mlb", "baseball"),
        ("Colorado Rockies", "Rockies", "COL", "mlb", "baseball"),
        ("New York Yankees", "Yankees", "NYY", "mlb", "baseball"),
        ("Tampa Bay Rays", "Rays", "TB", "mlb", "baseball"),
        ("Detroit Tigers", "Tigers", "DET", "mlb", "baseball"),
        ("Tampa Bay Lightning", "Lightning", "TB", "nhl", "hockey"),
        ("Detroit Red Wings", "Red Wings", "DET", "nhl", "hockey"),
        ("South Florida Bulls", "South Florida", "USF", "womens-college-volleyball", "volleyball"),
        ("Dayton Flyers", "Dayton", "DAY", "womens-college-volleyball", "volleyball"),
        ("Seattle Mariners", "Mariners", "SEA", "mlb", "baseball"),
        ("Maryland Terrapins", "Maryland", "MD", "college-football", "football"),
        ("Portland Sea Dogs", "Sea Dogs", "POR", "milb-aa", "baseball"),
    ];

    const LABELS: [&str; 5] = ["EFL Championship", "NCAA Football", "Soccer", "Football", "Big Ten"];

    fn index() -> TeamIdentityIndex {
        let rows: Vec<TeamRow> = CACHED
            .iter()
            .map(|(name, short, abbreviation, league, sport)| {
                TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
            })
            .collect();
        TeamIdentityIndex::new(&rows, &LABELS.map(str::to_string))
    }

    fn refine(index: &TeamIdentityIndex, side: &str, anchor: Anchor) -> Option<String> {
        index.refine_side(side, anchor, &std::collections::BTreeSet::new(), &())
    }

    #[test]
    fn provider_junk_is_stripped_to_the_team() {
        let index = index();
        for (side, anchor, expected) in [
            ("B1G Football - Howard", Anchor::End, "Howard"),
            ("Big 12 Football: Washington St.", Anchor::End, "Washington St."),
            ("No. 13 Texas Tech", Anchor::End, "Texas Tech"),
            ("Indiana (Big Ten Network)", Anchor::Start, "Indiana"),
            ("Michigan State (Big Ten Network)", Anchor::Start, "Michigan State"),
            ("West Brom @   London", Anchor::Start, "West Brom"),
            ("TOLEDO | 9.12  | ESPN+", Anchor::Start, "TOLEDO"),
            ("ALCORN STATE (IN MEMPHIS, TN)", Anchor::Start, "ALCORN STATE"),
            ("+ 01: EFL Championship Derby", Anchor::End, "Derby"),
            ("US (Peacock 057): Home Feed: NYY", Anchor::End, "NYY"),
            ("Ohio State Buckeyes Football", Anchor::End, "Ohio State Buckeyes"),
            ("Soccer Ohio State", Anchor::End, "Ohio State"),
        ] {
            assert_eq!(refine(&index, side, anchor).as_deref(), Some(expected), "{side}");
        }
    }

    #[test]
    fn a_state_lookup_returns_the_original_spelling() {
        let index = index();
        assert_eq!(refine(&index, "Big 12 Football: Kansas St.", Anchor::End).as_deref(), Some("Kansas St."));
        assert_eq!(span_key("Washington St."), vec!["washington".to_string(), "state".to_string()]);
    }

    #[test]
    fn a_side_is_left_alone_when_nothing_can_be_stripped() {
        let index = index();
        for (side, anchor) in [
            ("Kansas St.", Anchor::Start),
            ("Ohio State", Anchor::End),
            ("Tampa Bay Lightning", Anchor::End),
            ("Miami (OH)", Anchor::Start),
            ("St. Louis City", Anchor::End),
            ("UAlbany", Anchor::Start),
            ("FOX College Football - Big Ten: Oklahoma State", Anchor::End),
            ("Ohio Wesleyan", Anchor::End),
            ("Georgia Tech Yellow", Anchor::End),
            ("Wisconsin Fri", Anchor::Start),
            ("SF Giants", Anchor::End),
            ("NY Giants", Anchor::End),
            ("Arizona D-backs", Anchor::End),
            ("Dallas FC", Anchor::End),
            ("MLTT - Week 1, Day 1", Anchor::End),
            ("US Open: Day #13 - Court 11", Anchor::End),
        ] {
            assert_eq!(refine(&index, side, anchor), None, "{side}");
        }
    }

    #[test]
    fn a_hyphen_after_a_team_is_a_boundary() {
        let index = index();
        for (side, expected) in [
            ("Ohio - Big Ten Network", "Ohio"),
            ("Howard - Big Ten Network", "Howard"),
            ("Toledo - Day #1", "Toledo"),
            ("Michigan - Post Match Press Conference", "Michigan"),
            ("Michigan State - Big Ten Network", "Michigan State"),
        ] {
            for anchor in [Anchor::Start, Anchor::End] {
                assert_eq!(refine(&index, side, anchor).as_deref(), Some(expected), "{side}");
            }
        }
        // An unknown team across the hyphen leaves the hyphen as the boundary.
        for anchor in [Anchor::Start, Anchor::End] {
            assert_eq!(refine(&index, "Ohio - Wesleyan", anchor).as_deref(), Some("Ohio"));
        }
    }

    #[test]
    fn a_hyphen_inside_a_known_name_is_not_a_boundary() {
        let mut rows: Vec<TeamRow> = CACHED
            .iter()
            .map(|(name, short, abbreviation, league, sport)| {
                TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
            })
            .collect();
        rows.push(TeamRow::new(
            "Ohio Wesleyan Battling Bishops",
            Some("Ohio Wesleyan"),
            Some("OWU"),
            "college-football",
            "football",
        ));
        let known = TeamIdentityIndex::new(&rows, &LABELS.map(str::to_string));
        assert_eq!(refine(&known, "Ohio - Wesleyan", Anchor::End), None);
        assert_eq!(refine(&known, "Ohio - Wesleyan Battling Bishops", Anchor::End), None);
        assert_eq!(
            refine(&known, "Ohio - Wesleyan (Big Ten Network)", Anchor::Start).as_deref(),
            Some("Ohio - Wesleyan")
        );
        assert_eq!(refine(&known, "Ohio - Big Ten Network", Anchor::End).as_deref(), Some("Ohio"));
    }

    #[test]
    fn labels_come_from_data_not_code() {
        let rows: Vec<TeamRow> = CACHED
            .iter()
            .map(|(name, short, abbreviation, league, sport)| {
                TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
            })
            .collect();
        let bare = TeamIdentityIndex::new(&rows, &[]);
        assert_eq!(refine(&bare, "+ 01: EFL Championship Derby", Anchor::End), None);
        let labelled = TeamIdentityIndex::new(&rows, &["EFL Championship".to_string()]);
        assert_eq!(refine(&labelled, "+ 01: EFL Championship Derby", Anchor::End).as_deref(), Some("Derby"));
    }

    #[test]
    fn ties_go_to_the_run_nearest_the_anchor() {
        let index = index();
        assert_eq!(refine(&index, "Howard | Indiana", Anchor::End).as_deref(), Some("Indiana"));
        assert_eq!(refine(&index, "Howard | Indiana", Anchor::Start).as_deref(), Some("Howard"));
    }

    #[test]
    fn the_longest_surface_wins() {
        let index = index();
        assert_eq!(refine(&index, "B1G Football - Ohio State", Anchor::End).as_deref(), Some("Ohio State"));
    }

    #[test]
    fn a_weekday_beside_the_teams_own_date_is_junk() {
        let index = index();
        let junk: std::collections::BTreeSet<String> = ["sun".to_string()].into_iter().collect();
        assert_eq!(index.refine_side("Maryland Sun @", Anchor::End, &junk, &()), Some("Maryland".to_string()));
        // A team genuinely named "Sun" is a surface in its own right and is
        // never touched, because the whole side is already a surface.
        let rows = vec![TeamRow::new("Connecticut Sun", Some("Sun"), Some("CONN"), "wnba", "basketball")];
        let conn = TeamIdentityIndex::new(&rows, &[]);
        assert_eq!(conn.refine_side("Connecticut Sun", Anchor::End, &junk, &()), None);
    }

    #[test]
    fn an_alias_surface_is_a_refinement_target() {
        let mut surfaces = super::ExtraSurfaces::default();
        surfaces.0.insert(vec!["kzoo".to_string()], vec!["Western Michigan Broncos".to_string()]);
        let rows_with_wmu = {
            let mut rows: Vec<TeamRow> = CACHED
                .iter()
                .map(|(name, short, abbreviation, league, sport)| {
                    TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
                })
                .collect();
            rows.push(TeamRow::new(
                "Western Michigan Broncos",
                Some("Western Michigan"),
                Some("WMU"),
                "college-football",
                "football",
            ));
            rows
        };
        let index = TeamIdentityIndex::new(&rows_with_wmu, &LABELS.map(str::to_string));
        // The alias names a team, so the run is a surface; the remainder is junk.
        assert_eq!(
            index
                .refine_side("Kzoo - Big Ten Network", Anchor::Start, &std::collections::BTreeSet::new(), &surfaces)
                .as_deref(),
            Some("Kzoo")
        );
    }

    #[test]
    fn short_codes_resolve_by_abbreviation_and_keep_ties() {
        let index = index();
        let resolution = index.resolve(Some("TB"));
        assert!(!resolution.exact);
        let leagues = resolution.leagues();
        assert!(leagues.contains("mlb"));
        assert!(leagues.contains("nhl"));
        // "SEA" resolves to the Mariners only: the Sea Dogs' code is POR.
        let resolution = index.resolve(Some("SEA"));
        assert!(resolution.identities.iter().any(|identity| identity.name == "Seattle Mariners"));
        assert!(!resolution.identities.iter().any(|identity| identity.name == "Portland Sea Dogs"));
    }

    #[test]
    fn a_full_name_is_an_exact_identity() {
        let index = index();
        let resolution = index.resolve(Some("San Francisco Giants"));
        assert!(resolution.exact);
        assert_eq!(resolution.leagues(), ["mlb".to_string()].into_iter().collect());
    }

    #[test]
    fn shared_nicknames_keep_every_reading() {
        let index = index();
        let resolution = index.resolve(Some("Giants"));
        let leagues = resolution.leagues();
        assert!(leagues.contains("nfl"), "{leagues:?}");
        assert!(leagues.contains("mlb"), "{leagues:?}");
    }

    #[test]
    fn the_fixture_gate_vetoes_only_with_evidence() {
        let index = index();
        assert!(index.len() >= 40);
        assert_eq!(
            index.verdict(Some("Tampa Bay Lightning"), Some("Detroit Red Wings"), "mlb"),
            FixtureVerdict::Contradicted
        );
        assert_eq!(
            index.verdict(Some("Tampa Bay Lightning"), Some("Detroit Red Wings"), "nhl"),
            FixtureVerdict::Supported
        );
        assert_eq!(
            index.verdict(Some("New York Mets"), Some("New York Jets"), "mlb"),
            FixtureVerdict::Unknown,
            "unresolvable sides defer"
        );
        assert_eq!(index.verdict(Some("Arizona D-backs"), Some("Colorado Rockies"), "mlb"), FixtureVerdict::Supported);
    }

    #[test]
    fn a_league_the_index_never_saw_is_refused_a_veto() {
        let index = index();
        assert!(!index.knows_league("custom.1"));
        assert!(index.knows_league("mlb"));
        assert_eq!(
            index.verdict(Some("Tampa Bay Lightning"), Some("Detroit Red Wings"), "custom.1"),
            FixtureVerdict::Contradicted
        );
    }

    #[test]
    fn learned_teams_only_widen_the_index() {
        let mut index = index();
        let taught = super::TaughtTeam {
            name: "Vanderbilt Commodores".to_string(),
            short_name: Some("Vanderbilt".to_string()),
            abbreviation: Some("VAN".to_string()),
            location: Some("Vanderbilt".to_string()),
            league: "womens-college-volleyball".to_string(),
            sport: "volleyball".to_string(),
        };
        let changed = index.learn(std::slice::from_ref(&taught));
        assert_eq!(changed.len(), 1);
        assert_eq!(index.learn(&[taught]), Vec::new(), "teaching twice is a no-op");
        let resolution = index.resolve(Some("Vanderbilt Commodores"));
        assert!(resolution.exact);
        assert!(resolution.leagues().contains("womens-college-volleyball"));
    }

    #[test]
    fn residual_contradiction_tells_same_city_teams_apart() {
        assert!(residual_contradicts("tampa bay lightning", "tampa bay rays"));
        assert!(!residual_contradicts("rays", "tampa bay rays"));
        assert!(!residual_contradicts("us seattle sounders a", "seattle sounders fc"));
        assert!(!residual_contradicts("seattle", "seattle seahawks"));
    }

    #[test]
    fn refinements_with_an_unknown_caller_lookup_still_work() {
        let index = index();
        let empty = super::ExtraSurfaces::default();
        assert_eq!(
            index.refine_side("Howard | Indiana", Anchor::End, &std::collections::BTreeSet::new(), &empty).as_deref(),
            Some("Indiana")
        );
        assert_eq!(TeamNameLookup::extra_surfaces(&(), &[] as &[String]), None);
    }
}
