//! Feed-side detection from a team name in the stream name.

use crate::{
    matching::{
        classifier::{ClassifiedStream, FeedSide, MatchupSplit, StreamCategory},
        constants, country,
        normalizer::{normalize_for_matching, translate_cities},
        team_matcher::{best_name_score, normalize_alias_table, UserAlias},
    },
    model::{Event, Team},
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::OnceLock,
};

const GENERIC: [&str; 43] = [
    "fc", "cf", "sc", "afc", "ac", "as", "ss", "cd", "sv", "fk", "bk", "if", "ff", "hc", "club", "city", "state",
    "united", "real", "inter", "athletic", "sporting", "national", "team", "live", "sports", "sport", "tv", "hd",
    "uhd", "fhd", "sd", "new", "los", "san", "las", "st", "saint", "north", "south", "east", "west", "central",
];
const GENERIC_EXTRA: [&str; 5] = ["de", "la", "el", "los", "san"];
const NOISE_CODES: [&str; 36] = [
    "in", "at", "on", "to", "of", "or", "no", "by", "as", "is", "it", "up", "if", "so", "tv", "hd", "sd", "am", "pm",
    "et", "pt", "ct", "mt", "vs", "de", "la", "el", "en", "le", "du", "al", "fc", "sc", "cf", "ac", "st",
];
const CLUB_TAGS: [&str; 16] =
    ["fc", "cf", "sc", "afc", "ac", "as", "ss", "cd", "sv", "fk", "bk", "if", "ff", "hc", "club", "utd"];

fn tokens_of(text: &str) -> Vec<String> {
    normalize_for_matching(text).split_whitespace().map(str::to_string).collect()
}

fn is_generic(token: &str) -> bool { GENERIC.contains(&token) || GENERIC_EXTRA.contains(&token) }

#[derive(Debug, Clone, Default)]
struct TeamForms {
    surfaces: Vec<Vec<String>>,
    codes: BTreeSet<String>,
}

impl TeamForms {
    fn add_surface(&mut self, tokens: Vec<String>) {
        if tokens.is_empty() || tokens.iter().all(|token| token.is_empty()) {
            return;
        }
        if !self.surfaces.contains(&tokens) {
            self.surfaces.push(tokens);
        }
    }
    fn add_text(&mut self, text: &str) {
        let tokens = tokens_of(text);
        self.add_surface(tokens);
    }
}

fn builtin_reverse() -> &'static HashMap<String, Vec<Vec<String>>> {
    static MAP: OnceLock<HashMap<String, Vec<Vec<String>>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        for (alias, canonical) in constants::team_aliases() {
            let alias_tokens = tokens_of(alias);
            if alias_tokens.is_empty() {
                continue;
            }
            let key = normalize_for_matching(canonical);
            let list = map.entry(key).or_default();
            if !list.contains(&alias_tokens) {
                list.push(alias_tokens);
            }
        }
        map
    })
}

fn build_forms(team: &Team, event: &Event, aliases: &[UserAlias]) -> TeamForms {
    let mut forms = TeamForms::default();
    forms.add_text(&team.name);
    forms.add_text(&team.short_name);
    if let Some(location) = team.location.as_deref() {
        forms.add_text(location);
    }
    let name_tokens = tokens_of(&team.name);
    let short_tokens = tokens_of(&team.short_name);
    let location_tokens = team.location.as_deref().map(tokens_of).unwrap_or_default();
    // City prefix and mascot suffix derived from name against short/location.
    for anchor in [&short_tokens, &location_tokens] {
        if anchor.is_empty() || anchor.len() >= name_tokens.len() {
            continue;
        }
        if name_tokens.ends_with(anchor) {
            let prefix = name_tokens[..name_tokens.len() - anchor.len()].to_vec();
            if !prefix.iter().all(|token| is_generic(token)) {
                forms.add_surface(prefix);
            }
        }
        if name_tokens.starts_with(anchor) {
            let suffix = name_tokens[anchor.len()..].to_vec();
            if !suffix.iter().all(|token| is_generic(token)) {
                forms.add_surface(suffix);
            }
        }
    }
    if name_tokens.len() >= 2 {
        if let Some(last) = name_tokens.last() {
            if !is_generic(last) {
                forms.add_surface(vec![last.clone()]);
            }
        }
    }
    // User aliases for this team in this league.
    let name_norm = normalize_for_matching(&team.name);
    let short_norm = normalize_for_matching(&team.short_name);
    let location_norm = team.location.as_deref().map(normalize_for_matching).unwrap_or_default();
    for alias in aliases {
        if !alias.league.eq_ignore_ascii_case(&event.league) {
            continue;
        }
        let canonical = normalize_for_matching(&alias.team_name);
        if canonical == name_norm || canonical == short_norm || canonical == location_norm {
            forms.add_text(&alias.alias);
        }
    }
    // Built-in aliases whose canonical matches this team. A location alone
    // does not name the team: one city can host several teams, so an alias
    // whose canonical is only the location would claim that alias for every
    // team based there.
    for form in [&name_norm, &short_norm] {
        if form.is_empty() {
            continue;
        }
        if let Some(list) = builtin_reverse().get(form) {
            for alias_tokens in list {
                forms.add_surface(alias_tokens.clone());
            }
        }
    }
    // Localized country variants.
    let mut country_forms: Vec<String> = vec![team.name.clone(), team.short_name.clone()];
    if let Some(location) = team.location.as_deref() {
        country_forms.push(location.to_string());
    }
    for form in &country_forms {
        if let Some(canonical) = country::resolve(form) {
            for variant in country::variants_for(canonical) {
                forms.add_surface(tokens_of(variant));
            }
        }
        for variant in country::variants_for(form) {
            forms.add_surface(tokens_of(variant));
        }
    }
    // Abbreviation codes.
    let abbreviation = normalize_for_matching(&team.abbreviation);
    if abbreviation.chars().count() >= 2
        && !abbreviation.contains(' ')
        && !constants::is_abbreviation_stopword(&abbreviation)
        && !NOISE_CODES.contains(&abbreviation.as_str())
    {
        forms.codes.insert(abbreviation.clone());
        for (alternate, canonical) in constants::ALTERNATE_TEAM_CODES {
            if canonical == abbreviation {
                let alternate = alternate.to_string();
                if !constants::is_abbreviation_stopword(&alternate) && !NOISE_CODES.contains(&alternate.as_str()) {
                    forms.codes.insert(alternate);
                }
            }
            if alternate == abbreviation {
                forms.codes.insert(canonical.to_string());
            }
        }
    }
    forms
}

fn remove_shared(home: &mut TeamForms, away: &mut TeamForms) {
    let shared_surfaces: Vec<Vec<String>> =
        home.surfaces.iter().filter(|surface| away.surfaces.contains(surface)).cloned().collect();
    home.surfaces.retain(|surface| !shared_surfaces.contains(surface));
    away.surfaces.retain(|surface| !shared_surfaces.contains(surface));
    let shared_codes: Vec<String> = home.codes.intersection(&away.codes).cloned().collect();
    for code in shared_codes {
        home.codes.remove(&code);
        away.codes.remove(&code);
    }
}

#[derive(Debug, Clone)]
struct RawToken {
    raw: String,
    norm: String,
    clause: usize,
    bracketed: bool,
}

fn parse_tokens(text: &str) -> Vec<RawToken> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut clause = 0usize;
    let mut bracket_depth = 0usize;
    let mut clause_bracketed = false;
    let mut current = String::new();
    let flush_token = |current: &mut String, tokens: &mut Vec<RawToken>, clause: usize, bracketed: bool| {
        if current.is_empty() {
            return;
        }
        let raw = std::mem::take(current);
        let norm = normalize_for_matching(&raw);
        if !norm.is_empty() {
            // A raw token may normalize to several tokens; keep them together
            // under the first normalized form joined by spaces is not usable,
            // so split them sharing the raw spelling.
            for part in norm.split_whitespace() {
                tokens.push(RawToken { raw: raw.clone(), norm: part.to_string(), clause, bracketed });
            }
        }
    };
    for (index, character) in chars.iter().enumerate() {
        let character = *character;
        if character == '(' || character == '[' {
            flush_token(&mut current, &mut tokens, clause, clause_bracketed);
            clause += 1;
            bracket_depth += 1;
            clause_bracketed = true;
            continue;
        }
        if character == ')' || character == ']' {
            flush_token(&mut current, &mut tokens, clause, clause_bracketed);
            clause += 1;
            bracket_depth = bracket_depth.saturating_sub(1);
            clause_bracketed = bracket_depth > 0;
            continue;
        }
        if "|/:;,\u{2022}\u{00B7}\u{2013}\u{2014}".contains(character) {
            flush_token(&mut current, &mut tokens, clause, clause_bracketed);
            clause += 1;
            clause_bracketed = bracket_depth > 0;
            continue;
        }
        if character == '-' {
            let prev_space = index == 0 || chars.get(index.wrapping_sub(1)).is_some_and(|c| c.is_whitespace());
            let next_space = chars.get(index + 1).is_some_and(|c| c.is_whitespace());
            flush_token(&mut current, &mut tokens, clause, clause_bracketed);
            if prev_space || next_space {
                clause += 1;
                clause_bracketed = bracket_depth > 0;
            }
            continue;
        }
        if matches!(character, '\'' | '`' | '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{00B4}') {
            continue;
        }
        if character.is_alphanumeric() {
            current.push(character);
        } else {
            flush_token(&mut current, &mut tokens, clause, clause_bracketed);
        }
    }
    flush_token(&mut current, &mut tokens, clause, clause_bracketed);
    tokens
}

#[derive(Debug, Clone)]
struct Clause {
    bracketed: bool,
    tokens: Vec<RawToken>,
}

fn clauses_from_tokens(tokens: &[RawToken]) -> Vec<Clause> {
    let mut clauses: Vec<Clause> = Vec::new();
    for token in tokens {
        match clauses.last_mut() {
            Some(last) if last.tokens.last().is_some_and(|prev| prev.clause == token.clause) => {
                last.tokens.push(token.clone());
                if token.bracketed {
                    last.bracketed = true;
                }
            }
            _ => clauses.push(Clause { bracketed: token.bracketed, tokens: vec![token.clone()] }),
        }
    }
    clauses
        .into_iter()
        .filter(|clause| !clause.tokens.iter().all(|token| token.norm == "date_mask" || token.norm == "time_mask"))
        .map(|mut clause| {
            clause.tokens.retain(|token| token.norm != "date_mask" && token.norm != "time_mask");
            clause
        })
        .filter(|clause| !clause.tokens.is_empty())
        .collect()
}

fn mention_candidates(forms: &TeamForms, team: &Team) -> Vec<Vec<String>> {
    let mut candidates: Vec<Vec<String>> = forms.surfaces.clone();
    let short_tokens = tokens_of(&team.short_name);
    let name_tokens = tokens_of(&team.name);
    let mascot: Vec<String> =
        name_tokens.last().filter(|token| !is_generic(token)).map(|token| vec![token.clone()]).unwrap_or_default();
    let suffixes: Vec<Vec<String>> = [short_tokens.clone(), mascot].into_iter().filter(|v| !v.is_empty()).collect();
    let mut prefixes: Vec<Vec<String>> = forms.surfaces.clone();
    for code in &forms.codes {
        prefixes.push(vec![code.clone()]);
    }
    if let Some(location) = team.location.as_deref() {
        prefixes.push(tokens_of(location));
    }
    for prefix in &prefixes {
        for suffix in &suffixes {
            if prefix == suffix {
                continue;
            }
            if prefix.iter().any(|token| suffix.contains(token)) {
                continue;
            }
            let mut combo = prefix.clone();
            combo.extend(suffix.iter().cloned());
            if !candidates.contains(&combo) {
                candidates.push(combo);
            }
        }
    }
    // Optional club tags around an exact surface.
    let base = candidates.clone();
    for candidate in base {
        for tag in CLUB_TAGS {
            let mut leading = vec![tag.to_string()];
            leading.extend(candidate.iter().cloned());
            if !candidates.contains(&leading) {
                candidates.push(leading);
            }
            let mut trailing = candidate.clone();
            trailing.push(tag.to_string());
            if !candidates.contains(&trailing) {
                candidates.push(trailing);
            }
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.len()));
    candidates
}

fn core_tokens(raw_side: &str, from_start: bool) -> Vec<String> {
    // Strip bracketed segments, then split on delimiters.
    let mut stripped = String::new();
    let mut depth = 0usize;
    for character in raw_side.chars() {
        if character == '(' || character == '[' {
            if depth == 0 {
                stripped.push('|');
            }
            depth += 1;
            continue;
        }
        if character == ')' || character == ']' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                stripped.push('|');
            }
            continue;
        }
        if depth == 0 {
            stripped.push(character);
        }
    }
    let segments: Vec<&str> = stripped
        .split(|c| "|/:;,\u{2022}\u{00B7}\u{2013}\u{2014}".contains(c))
        .flat_map(|part| part.split(" - "))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let chosen = if from_start { segments.first() } else { segments.last() };
    chosen.map(|part| tokens_of(part)).unwrap_or_default()
}

fn window_matches(tokens: &[RawToken], candidate: &[String], full_name: &[String]) -> bool {
    if candidate.is_empty() || candidate.len() > tokens.len() {
        return false;
    }
    let norms: Vec<String> = tokens.iter().map(|token| token.norm.clone()).collect();
    if norms[..candidate.len()] != candidate[..] {
        return false;
    }
    let first_clause = tokens.first().map(|token| token.clause);
    let same_clause = tokens[..candidate.len()].iter().all(|token| Some(token.clause) == first_clause);
    same_clause || candidate == full_name
}

fn suffix_matches(tokens: &[RawToken], candidate: &[String], full_name: &[String]) -> bool {
    if candidate.is_empty() || candidate.len() > tokens.len() {
        return false;
    }
    let start = tokens.len() - candidate.len();
    let Some(window) = tokens.get(start..) else { return false };
    let norms: Vec<String> = window.iter().map(|token| token.norm.clone()).collect();
    if norms[..] != candidate[..] {
        return false;
    }
    let first_clause = window.first().map(|token| token.clause);
    let same_clause = window.iter().all(|token| Some(token.clause) == first_clause);
    same_clause || candidate == full_name
}

fn best_boundary(
    tokens: &[RawToken],
    at_start: bool,
    home: (&[Vec<String>], &[String]),
    away: (&[Vec<String>], &[String]),
) -> Option<(bool, Vec<String>)> {
    let mut best: Option<(bool, Vec<String>)> = None;
    for (is_home, (candidates, full)) in [(true, home), (false, away)] {
        for candidate in candidates {
            let matches = if at_start {
                window_matches(tokens, candidate, full)
            } else {
                suffix_matches(tokens, candidate, full)
            };
            if !matches {
                continue;
            }
            match &best {
                Some((_, best_candidate)) if best_candidate.len() > candidate.len() => {}
                Some((best_home, best_candidate))
                    if best_candidate.len() == candidate.len() && *best_home != is_home =>
                {
                    // The same span names both teams; it is not a boundary.
                    return None;
                }
                Some((_, best_candidate)) if best_candidate.len() == candidate.len() => {}
                _ => best = Some((is_home, candidate.clone())),
            }
        }
    }
    best
}

fn trim_boundary_start(
    tokens: &mut Vec<RawToken>,
    event: &Event,
    home_forms: &TeamForms,
    away_forms: &TeamForms,
) -> bool {
    let home_candidates = mention_candidates(home_forms, &event.home);
    let away_candidates = mention_candidates(away_forms, &event.away);
    let home_full = tokens_of(&event.home.name);
    let away_full = tokens_of(&event.away.name);
    let Some((is_home, candidate)) =
        best_boundary(tokens, true, (&home_candidates, &home_full), (&away_candidates, &away_full))
    else {
        return false;
    };
    tokens.drain(..candidate.len());
    let (full, forms) = if is_home { (&home_full, home_forms) } else { (&away_full, away_forms) };
    if candidate != *full && window_matches(tokens, full, full) {
        tokens.drain(..full.len());
        if tokens.first().is_some_and(|token| forms.codes.contains(&token.norm)) {
            tokens.drain(..1);
        }
    }
    true
}

fn trim_boundary_end(
    tokens: &mut Vec<RawToken>,
    event: &Event,
    home_forms: &TeamForms,
    away_forms: &TeamForms,
) -> bool {
    let home_candidates = mention_candidates(home_forms, &event.home);
    let away_candidates = mention_candidates(away_forms, &event.away);
    let home_full = tokens_of(&event.home.name);
    let away_full = tokens_of(&event.away.name);
    let Some((is_home, candidate)) =
        best_boundary(tokens, false, (&home_candidates, &home_full), (&away_candidates, &away_full))
    else {
        return false;
    };
    tokens.truncate(tokens.len() - candidate.len());
    let (full, forms) = if is_home { (&home_full, home_forms) } else { (&away_full, away_forms) };
    if candidate != *full && suffix_matches(tokens, full, full) {
        tokens.truncate(tokens.len() - full.len());
        if tokens.last().is_some_and(|token| forms.codes.contains(&token.norm)) {
            tokens.truncate(tokens.len() - 1);
        }
    }
    true
}

fn trim_end(tokens: &mut Vec<RawToken>, candidates: &[Vec<String>], full_name: &[String], raw_side: Option<&str>) {
    let norms: Vec<String> = tokens.iter().map(|token| token.norm.clone()).collect();
    for candidate in candidates {
        if candidate.is_empty() || candidate.len() > norms.len() {
            continue;
        }
        let start = norms.len() - candidate.len();
        if norms[start..] != candidate[..] {
            continue;
        }
        let same_clause = {
            let first_clause = tokens.get(start).map(|token| token.clause);
            tokens[start..].iter().all(|token| Some(token.clause) == first_clause)
        };
        if !same_clause && candidate != full_name {
            continue;
        }
        tokens.truncate(start);
        return;
    }
    if let Some(raw) = raw_side {
        let core = core_tokens(raw, false);
        if !core.is_empty() && core.len() <= norms.len() && norms[norms.len() - core.len()..] == core[..] {
            tokens.truncate(norms.len() - core.len());
        }
    }
}

fn trim_start(tokens: &mut Vec<RawToken>, candidates: &[Vec<String>], full_name: &[String], raw_side: Option<&str>) {
    let norms: Vec<String> = tokens.iter().map(|token| token.norm.clone()).collect();
    for candidate in candidates {
        if candidate.is_empty() || candidate.len() > norms.len() {
            continue;
        }
        if norms[..candidate.len()] != candidate[..] {
            continue;
        }
        let same_clause = {
            let first_clause = tokens.first().map(|token| token.clause);
            tokens[..candidate.len()].iter().all(|token| Some(token.clause) == first_clause)
        };
        if !same_clause && candidate != full_name {
            continue;
        }
        tokens.drain(..candidate.len());
        return;
    }
    if let Some(raw) = raw_side {
        let core = core_tokens(raw, true);
        if !core.is_empty() && core.len() <= norms.len() && norms[..core.len()] == core[..] {
            tokens.drain(..core.len());
        }
    }
}

fn side_forms_for_raw<'a>(
    raw: Option<&str>,
    event: &'a Event,
    home_forms: &TeamForms,
    away_forms: &TeamForms,
) -> Option<(&'a Team, Vec<Vec<String>>)> {
    let raw = raw?;
    let primary = raw.split(['(', '[']).next().unwrap_or(raw);
    let norm = {
        let primary_norm = normalize_for_matching(primary);
        if primary_norm.is_empty() {
            normalize_for_matching(raw)
        } else {
            primary_norm
        }
    };
    if norm.is_empty() {
        return None;
    }
    let exact = |forms: &TeamForms| forms.surfaces.iter().any(|surface| surface.join(" ") == norm);
    let home_exact = exact(home_forms);
    let away_exact = exact(away_forms);
    let (team, forms) = match (home_exact, away_exact) {
        (true, false) => (&event.home, home_forms),
        (false, true) => (&event.away, away_forms),
        _ => {
            let home_score = best_name_score(&norm, &event.home);
            let away_score = best_name_score(&norm, &event.away);
            if home_score >= away_score {
                (&event.home, home_forms)
            } else {
                (&event.away, away_forms)
            }
        }
    };
    Some((team, mention_candidates(forms, team)))
}

fn is_upper_code(raw: &str) -> bool {
    raw.chars().count() >= 2
        && raw.chars().all(|c| c.is_alphabetic())
        && raw.chars().any(|c| c.is_uppercase())
        && raw == raw.to_uppercase()
}

fn scan_clauses(clauses: &[Clause], home: &TeamForms, away: &TeamForms) -> Option<FeedSide> {
    match scan_clauses_flags(clauses, home, away, true) {
        (true, false) => Some(FeedSide::Home),
        (false, true) => Some(FeedSide::Away),
        _ => None,
    }
}

fn scan_clauses_flags(clauses: &[Clause], home: &TeamForms, away: &TeamForms, strict_code_case: bool) -> (bool, bool) {
    let mut home_found = false;
    let mut away_found = false;
    for clause in clauses {
        let norms: Vec<String> = clause.tokens.iter().map(|token| token.norm.clone()).collect();
        let mut index = 0usize;
        while index < norms.len() {
            let mut best_len = 0usize;
            let mut best_home = false;
            let mut best_away = false;
            for (forms, is_home) in [(home, true), (away, false)] {
                for surface in &forms.surfaces {
                    if surface.is_empty() || index + surface.len() > norms.len() {
                        continue;
                    }
                    if norms[index..index + surface.len()] == surface[..] {
                        if surface.len() > best_len {
                            best_len = surface.len();
                            best_home = is_home;
                            best_away = !is_home;
                        } else if surface.len() == best_len {
                            if is_home {
                                best_home = true;
                            } else {
                                best_away = true;
                            }
                        }
                    }
                }
                // Codes as single-token matches under the raw-case rule.
                if let Some(token) = clause.tokens.get(index) {
                    if forms.codes.contains(&token.norm) {
                        let sole_bracket =
                            clause.bracketed && clause.tokens.len() == 1 && token.norm.chars().count() >= 3;
                        let code_matches = if strict_code_case {
                            is_upper_code(&token.raw) || sole_bracket
                        } else {
                            token.norm.chars().count() >= 2 && !constants::is_abbreviation_stopword(&token.norm)
                        };
                        if code_matches {
                            let len = 1usize;
                            if len > best_len {
                                best_len = len;
                                best_home = is_home;
                                best_away = !is_home;
                            } else if len == best_len {
                                if is_home {
                                    best_home = true;
                                } else {
                                    best_away = true;
                                }
                            }
                        }
                    }
                }
            }
            if best_len > 0 {
                if best_home {
                    home_found = true;
                }
                if best_away {
                    away_found = true;
                }
                index += best_len;
            } else {
                index += 1;
            }
        }
    }
    (home_found, away_found)
}

fn capture_matches_team(captured: &str, team: &Team) -> bool {
    let norm = normalize_for_matching(captured);
    if norm.is_empty() {
        return false;
    }
    if let Some(canonical) = normalize_alias_table().get(&norm) {
        if *canonical == normalize_for_matching(&team.name) || *canonical == normalize_for_matching(&team.short_name) {
            return true;
        }
    }
    if let Some(canonical) = country::resolve(captured) {
        if canonical == normalize_for_matching(&team.name) || canonical == normalize_for_matching(&team.short_name) {
            return true;
        }
    }
    best_name_score(&norm, team) >= constants::HIGH_CONFIDENCE_THRESHOLD
}

fn exact_form_match(tokens: &[String], forms: &TeamForms) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if forms.surfaces.iter().any(|surface| surface.as_slice() == tokens) {
        return true;
    }
    tokens.len() == 1
        && tokens[0].chars().count() >= 2
        && !constants::is_abbreviation_stopword(&tokens[0])
        && forms.codes.contains(&tokens[0])
}

fn match_feed_team_capture(captured: &str, event: &Event, aliases: &[UserAlias]) -> Option<FeedSide> {
    let mut home_forms = build_forms(&event.home, event, aliases);
    let mut away_forms = build_forms(&event.away, event, aliases);
    let capture_tokens = tokens_of(captured);
    match (exact_form_match(&capture_tokens, &home_forms), exact_form_match(&capture_tokens, &away_forms)) {
        (true, false) => return Some(FeedSide::Home),
        (false, true) => return Some(FeedSide::Away),
        (true, true) => return None,
        (false, false) => {}
    }
    remove_shared(&mut home_forms, &mut away_forms);
    let translated = translate_cities(captured);
    let clauses = clauses_from_tokens(&parse_tokens(&translated));
    let (home_found, away_found) = scan_clauses_flags(&clauses, &home_forms, &away_forms, false);
    match (home_found, away_found) {
        (true, false) => return Some(FeedSide::Home),
        (false, true) => return Some(FeedSide::Away),
        (true, true) => return None,
        (false, false) => {}
    }
    let home = capture_matches_team(captured, &event.home);
    let away = capture_matches_team(captured, &event.away);
    match (home, away) {
        (true, false) => Some(FeedSide::Home),
        (false, true) => Some(FeedSide::Away),
        _ => None,
    }
}

/// Resolves the feed side of a classified stream against its event.
#[must_use]
pub fn resolve_event_feed_side(
    classified: &ClassifiedStream,
    event: &Event,
    user_aliases: &[UserAlias],
) -> Option<FeedSide> {
    if let Some(side) = classified.feed_hint {
        return Some(side);
    }
    if let Some(captured) = classified.feed_team_hint.as_deref() {
        return match_feed_team_capture(captured, event, user_aliases);
    }
    if classified.category != StreamCategory::TeamVsTeam {
        return None;
    }
    let split = classified.matchup_split.as_ref()?;
    let mut home_forms = build_forms(&event.home, event, user_aliases);
    let mut away_forms = build_forms(&event.away, event, user_aliases);
    let home_original = home_forms.clone();
    let away_original = away_forms.clone();
    remove_shared(&mut home_forms, &mut away_forms);

    let clauses: Vec<Clause> = match split {
        MatchupSplit::CustomSpan { start, end } => {
            let original = &classified.normalized.original;
            let before = original.get(..*start).unwrap_or_default();
            let after = original.get(*end..).unwrap_or_default();
            let before = translate_cities(before);
            let after = translate_cities(after);
            let mut tokens = parse_tokens(&before);
            tokens.extend(parse_tokens(&after));
            clauses_from_tokens(&tokens)
        }
        MatchupSplit::Separator { position, length } => {
            let text = &classified.feed_text;
            let left = text.get(..*position).unwrap_or_default();
            let right = text.get(position.saturating_add(*length)..).unwrap_or_default();
            let mut left_tokens = parse_tokens(left);
            let mut right_tokens = parse_tokens(right);
            if !trim_boundary_end(&mut left_tokens, event, &home_original, &away_original) {
                if let Some((team, candidates)) =
                    side_forms_for_raw(classified.team1.as_deref(), event, &home_original, &away_original)
                {
                    let full = tokens_of(&team.name);
                    trim_end(&mut left_tokens, &candidates, &full, classified.team1.as_deref());
                } else if let Some(raw) = classified.team1.as_deref() {
                    let candidates = vec![tokens_of(raw)];
                    trim_end(&mut left_tokens, &candidates, &[], Some(raw));
                }
            }
            if !trim_boundary_start(&mut right_tokens, event, &home_original, &away_original) {
                if let Some((team, candidates)) =
                    side_forms_for_raw(classified.team2.as_deref(), event, &home_original, &away_original)
                {
                    let full = tokens_of(&team.name);
                    trim_start(&mut right_tokens, &candidates, &full, classified.team2.as_deref());
                } else if let Some(raw) = classified.team2.as_deref() {
                    let candidates = vec![tokens_of(raw)];
                    trim_start(&mut right_tokens, &candidates, &[], Some(raw));
                }
            }
            let mut tokens = left_tokens;
            tokens.extend(right_tokens);
            clauses_from_tokens(&tokens)
        }
    };
    scan_clauses(&clauses, &home_forms, &away_forms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        matching::classifier::{classify_stream, ClassifyOptions, CustomRegexConfig},
        model::{Status, StatusState, Team},
    };
    use chrono::NaiveDate;

    fn support_team(name: &str, short_name: &str, abbreviation: &str, league: &str, sport: &str) -> Team {
        Team {
            id: format!("t-{abbreviation}"),
            provider: "espn".to_string(),
            name: name.to_string(),
            short_name: short_name.to_string(),
            abbreviation: abbreviation.to_string(),
            league: league.to_string(),
            sport: sport.to_string(),
            ..Team::default()
        }
    }

    fn support_event(id: &str, home: Team, away: Team, start_unix: i64, league: &str, sport: &str) -> Event {
        Event {
            id: id.to_string(),
            league: league.to_string(),
            sport: sport.to_string(),
            name: format!("{} at {}", away.name, home.name),
            short_name: format!("{} @ {}", away.abbreviation, home.abbreviation),
            start_unix,
            home,
            away,
            status: Status { state: StatusState::Scheduled, ..Status::default() },
            ..Event::default()
        }
    }

    fn day() -> NaiveDate { NaiveDate::from_ymd_opt(2026, 12, 27).expect("valid date") }

    fn nba_event() -> Event {
        let mut home = support_team("Oklahoma City Thunder", "Thunder", "OKC", "nba", "basketball");
        home.id = "home-id".to_string();
        home.location = Some("Oklahoma City".to_string());
        let mut away = support_team("Houston Rockets", "Rockets", "HOU", "nba", "basketball");
        away.id = "away-id".to_string();
        away.location = Some("Houston".to_string());
        support_event("nba-1", home, away, 1_767_000_000, "nba", "basketball")
    }

    fn resolve(stream: &str, event: &Event) -> Option<FeedSide> {
        let classified = classify_stream(stream, &ClassifyOptions::new(day()));
        assert_eq!(classified.category, StreamCategory::TeamVsTeam, "{stream}: {classified:?}");
        resolve_event_feed_side(&classified, event, &[])
    }

    fn resolve_with_aliases(stream: &str, event: &Event, aliases: &[UserAlias]) -> Option<FeedSide> {
        let classified = classify_stream(stream, &ClassifyOptions::new(day()));
        resolve_event_feed_side(&classified, event, aliases)
    }

    #[test]
    fn example_streams_resolve_to_their_team_side() {
        let event = nba_event();
        assert_eq!(
            resolve("NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena) @ 27 Dec 03:30 PM ET", &event),
            Some(FeedSide::Away)
        );
        assert_eq!(
            resolve("NBA League Pass 02: Rockets vs Thunder (Thunder In-Arena) @ 27 Dec 03:30 PM ET", &event),
            Some(FeedSide::Home)
        );
    }

    #[test]
    fn brackets_separators_and_feed_nouns() {
        let event = nba_event();
        assert_eq!(resolve("Rockets vs Thunder [HOU]", &event), Some(FeedSide::Away));
        assert_eq!(resolve("Rockets vs Thunder (Thunder)", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Rockets vs Thunder - Thunder Broadcast", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Rockets vs Thunder | Rockets Feed", &event), Some(FeedSide::Away));
        assert_eq!(resolve("Rockets vs Thunder // Rockets In-Arena", &event), Some(FeedSide::Away));
        assert_eq!(resolve("Rockets Feed - Rockets vs Thunder", &event), Some(FeedSide::Away));
        assert_eq!(resolve("Rockets vs Thunder Thunder Feed", &event), Some(FeedSide::Home));
    }

    #[test]
    fn abbreviations_and_in_arena_negative() {
        let mut home = support_team("Boston Celtics", "Celtics", "BOS", "nba", "basketball");
        home.location = Some("Boston".to_string());
        let mut away = support_team("Houston Rockets", "Rockets", "HOU", "nba", "basketball");
        away.location = Some("Houston".to_string());
        let event = support_event("nba-2", home, away, 1_767_000_000, "nba", "basketball");
        assert_eq!(resolve("Rockets vs Celtics [BOS]", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Rockets vs Celtics (OKC)", &event), None);
        // Lowercase bracketed code of length >= 3 as sole token.
        assert_eq!(resolve("Rockets vs Celtics [bos]", &event), Some(FeedSide::Home));
        // "In" in In-Arena must not match a code; the team token does the work.
        let event = nba_event();
        assert_eq!(resolve("Rockets vs Thunder (Rockets In-Arena)", &event), Some(FeedSide::Away));
    }

    #[test]
    fn kc_code_and_no_team_cases() {
        let mut home = support_team("Kansas City Chiefs", "Chiefs", "KC", "nfl", "football");
        home.location = Some("Kansas City".to_string());
        let mut away = support_team("Detroit Lions", "Lions", "DET", "nfl", "football");
        away.location = Some("Detroit".to_string());
        let event = support_event("nfl-1", home, away, 1_767_000_000, "nfl", "football");
        assert_eq!(resolve("Lions vs Chiefs [KC]", &event), Some(FeedSide::Home));
        let event = nba_event();
        assert_eq!(resolve("Rockets vs Thunder (National Broadcast)", &event), None);
        assert_eq!(resolve("Rockets vs Thunder (ESPN)", &event), None);
        assert_eq!(resolve("Rockets vs Thunder", &event), None);
        assert_eq!(resolve("Rockets vs OKC Thunder", &event), None);
        assert_eq!(resolve("Rockets vs Thunder (Rockets Thunder Feed)", &event), None);
    }

    #[test]
    fn no_feed_mark_names() {
        let mut home = support_team("Boston Celtics", "Celtics", "BOS", "nba", "basketball");
        home.location = Some("Boston".to_string());
        let mut away = support_team("Los Angeles Lakers", "Lakers", "LAL", "nba", "basketball");
        away.location = Some("Los Angeles".to_string());
        let event = support_event("nba-3", home, away, 1_767_000_000, "nba", "basketball");
        assert_eq!(resolve("Los Angeles Lakers vs Boston Celtics", &event), None);
    }

    #[test]
    fn same_city_derby() {
        let mut home = support_team("Los Angeles Lakers", "Lakers", "LAL", "nba", "basketball");
        home.location = Some("Los Angeles".to_string());
        let mut away = support_team("Los Angeles Clippers", "Clippers", "LAC", "nba", "basketball");
        away.location = Some("Los Angeles".to_string());
        let event = support_event("nba-4", home, away, 1_767_000_000, "nba", "basketball");
        assert_eq!(resolve("Los Angeles Lakers vs Los Angeles Clippers (Los Angeles Feed)", &event), None);
        assert_eq!(
            resolve("Los Angeles Lakers vs Los Angeles Clippers (Los Angeles Lakers Feed)", &event),
            Some(FeedSide::Home)
        );
        assert_eq!(resolve("Los Angeles Lakers vs Los Angeles Clippers (Clippers Feed)", &event), Some(FeedSide::Away));
    }

    #[test]
    fn prefix_overlap_teams() {
        let mut home = support_team("Ohio State Buckeyes", "Ohio State", "OSU", "college-football", "football");
        home.location = Some("Ohio State".to_string());
        let mut away = support_team("Ohio Bobcats", "Ohio", "OHIO", "college-football", "football");
        away.location = Some("Ohio".to_string());
        let event = support_event("cfb-1", home, away, 1_767_000_000, "college-football", "football");
        assert_eq!(resolve("Ohio Bobcats vs Ohio State Buckeyes (Ohio State Feed)", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Ohio Bobcats vs Ohio State Buckeyes (Ohio Feed)", &event), Some(FeedSide::Away));
    }

    #[test]
    fn aliases_resolve() {
        let event = nba_event();
        let aliases = vec![UserAlias {
            alias: "Space City".to_string(),
            team_name: "Houston Rockets".to_string(),
            league: "nba".to_string(),
        }];
        assert_eq!(
            resolve_with_aliases("Rockets vs Thunder (Space City Feed)", &event, &aliases),
            Some(FeedSide::Away)
        );
        // Built-in alias.
        let mut home = support_team("Manchester United", "Man United", "MUN", "eng.1", "soccer");
        home.location = Some("Manchester".to_string());
        let mut away = support_team("Manchester City", "Man City", "MCI", "eng.1", "soccer");
        away.location = Some("Manchester".to_string());
        let soccer = support_event("soc-1", home, away, 1_767_000_000, "eng.1", "soccer");
        assert_eq!(resolve("Manchester City vs Manchester United (Man Utd Feed)", &soccer), Some(FeedSide::Home));
        // Localized country.
        let mut brazil = support_team("Brazil", "Brazil", "BRA", "world-cup", "soccer");
        brazil.location = Some("Brazil".to_string());
        let mut argentina = support_team("Argentina", "Argentina", "ARG", "world-cup", "soccer");
        argentina.location = Some("Argentina".to_string());
        let country_event = support_event("wc-1", brazil, argentina, 1_767_000_000, "world-cup", "soccer");
        assert_eq!(resolve("Argentina vs Brazil (Brasil TV)", &country_event), Some(FeedSide::Home));
    }

    #[test]
    fn bare_full_name_feed_suffix_after_matchup() {
        let event = nba_event();
        assert_eq!(resolve("Rockets vs Thunder Houston Rockets HOU Feed", &event), Some(FeedSide::Away));
        assert_eq!(resolve("Rockets vs Thunder Oklahoma City Thunder OKC Feed", &event), None);
        assert_eq!(resolve("Rockets vs Thunder Thunder Thunder Feed", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Rockets vs Thunder (Rockets Thunder Feed)", &event), None);
    }

    #[test]
    fn custom_feed_team_same_city_derby() {
        let mut home = support_team("Los Angeles Lakers", "Lakers", "LAL", "nba", "basketball");
        home.location = Some("Los Angeles".to_string());
        let mut away = support_team("Los Angeles Clippers", "Clippers", "LAC", "nba", "basketball");
        away.location = Some("Los Angeles".to_string());
        let event = support_event("nba-5", home, away, 1_767_000_000, "nba", "basketball");
        let config = CustomRegexConfig::default().with_feed_team(r"\((?P<feed_team>[^)]+)\)");
        let options = ClassifyOptions::new(day()).with_custom_regex(&config);
        for (stream, expected) in [
            ("Los Angeles Lakers vs Los Angeles Clippers (Los Angeles Lakers)", Some(FeedSide::Home)),
            ("Los Angeles Lakers vs Los Angeles Clippers (Los Angeles Clippers)", Some(FeedSide::Away)),
            ("Los Angeles Lakers vs Los Angeles Clippers (Los Angeles)", None),
        ] {
            let classified = classify_stream(stream, &options);
            assert_eq!(resolve_event_feed_side(&classified, &event, &[]), expected, "{stream}");
        }
    }

    #[test]
    fn builtin_and_configured_badges_win_over_team_name() {
        let event = nba_event();
        let classified = classify_stream("Rockets vs Thunder (Home) (Rockets Feed)", &ClassifyOptions::new(day()));
        assert_eq!(resolve_event_feed_side(&classified, &event, &[]), Some(FeedSide::Home));
        let home_terms = vec!["HomeOf".to_string()];
        let options = ClassifyOptions::new(day()).with_feed_terms(&home_terms, &[]);
        let classified = classify_stream("Rockets vs Thunder (HomeOf) (Thunder Feed)", &options);
        assert_eq!(resolve_event_feed_side(&classified, &event, &[]), Some(FeedSide::Home));
    }

    #[test]
    fn apostrophe_team_names_resolve_in_feed_marks() {
        let mut home = support_team("Newell's Old Boys", "Newell's", "NOB", "arg.1", "soccer");
        home.location = Some("Rosario".to_string());
        let mut away = support_team("Rosario Central", "Central", "RC", "arg.1", "soccer");
        away.location = Some("Rosario".to_string());
        let event = support_event("arg-1", home, away, 1_767_000_000, "arg.1", "soccer");
        assert_eq!(resolve("Newell's Old Boys vs Rosario Central (Newell's Feed)", &event), Some(FeedSide::Home));
        assert_eq!(
            resolve("Newell's Old Boys vs Rosario Central (Newell\u{2019}s Feed)", &event),
            Some(FeedSide::Home)
        );
        assert_eq!(resolve("Newell's Old Boys vs Rosario Central (Newell`s Feed)", &event), Some(FeedSide::Home));
        assert_eq!(resolve("Newell's Old Boys vs Rosario Central (Newell's - Feed)", &event), Some(FeedSide::Home));
        assert_eq!(
            resolve("Newell's Old Boys vs Rosario Central (Newell\u{02BC}s Feed)", &event),
            Some(FeedSide::Home)
        );
        assert_eq!(
            resolve("Newell's Old Boys vs Rosario Central (Newell\u{00B4}s Feed)", &event),
            Some(FeedSide::Home)
        );
        assert_eq!(
            parse_tokens("Newell\u{02BC}s").iter().map(|token| token.norm.as_str()).collect::<Vec<_>>(),
            vec!["newells"]
        );
        assert_eq!(
            parse_tokens("Newell\u{00B4}s").iter().map(|token| token.norm.as_str()).collect::<Vec<_>>(),
            vec!["newells"]
        );
        assert_eq!(resolve("Newell's Old Boys vs Rosario Central", &event), None);
    }

    #[test]
    fn feed_team_capture_prefix_overlap_and_lowercase_codes() {
        let mut home = support_team("Ohio State Buckeyes", "Ohio State", "OSU", "college-football", "football");
        home.location = Some("Ohio State".to_string());
        let mut away = support_team("Ohio Bobcats", "Ohio", "OHIO", "college-football", "football");
        away.location = Some("Ohio".to_string());
        let event = support_event("cfb-2", home, away, 1_767_000_000, "college-football", "football");
        assert_eq!(match_feed_team_capture("Ohio State", &event, &[]), Some(FeedSide::Home));
        assert_eq!(match_feed_team_capture("Ohio State Feed", &event, &[]), Some(FeedSide::Home));
        assert_eq!(match_feed_team_capture("Ohio", &event, &[]), Some(FeedSide::Away));
        assert_eq!(match_feed_team_capture("Ohio and Ohio State", &event, &[]), None);
        assert_eq!(match_feed_team_capture("Ohio / Ohio State", &event, &[]), None);

        let mut boston = support_team("Boston Celtics", "Celtics", "BOS", "nba", "basketball");
        boston.location = Some("Boston".to_string());
        let mut rockets = support_team("Houston Rockets", "Rockets", "HOU", "nba", "basketball");
        rockets.location = Some("Houston".to_string());
        let nba = support_event("nba-code", boston, rockets, 1_767_000_000, "nba", "basketball");
        assert_eq!(match_feed_team_capture("bos", &nba, &[]), Some(FeedSide::Home));

        let mut chiefs = support_team("Kansas City Chiefs", "Chiefs", "KC", "nfl", "football");
        chiefs.location = Some("Kansas City".to_string());
        let mut lions = support_team("Detroit Lions", "Lions", "DET", "nfl", "football");
        lions.location = Some("Detroit".to_string());
        let nfl = support_event("nfl-code", chiefs, lions, 1_767_000_000, "nfl", "football");
        assert_eq!(match_feed_team_capture("kc", &nfl, &[]), Some(FeedSide::Home));
    }

    #[test]
    fn custom_feed_team_surrounding_context_resolves_against_nba_event() {
        let event = nba_event();
        let config = CustomRegexConfig::default()
            .with_feed_team(r"^NBA League Pass \d+:\s*.+\s+vs\s+.+\s+\((?P<feed_team>[A-Za-z]+)\s+In-Arena\)");
        let options = ClassifyOptions::new(day()).with_custom_regex(&config);
        let classified = classify_stream("NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena)", &options);
        assert_eq!(classified.category, StreamCategory::TeamVsTeam, "{classified:?}");
        assert_eq!(classified.feed_team_hint.as_deref(), Some("Rockets"));
        assert_eq!(resolve_event_feed_side(&classified, &event, &[]), Some(FeedSide::Away));
    }

    #[test]
    fn exact_form_match_prefers_punctuated_and_preserves_shared_ambiguity() {
        let mut home = support_team("Miami (OH) RedHawks", "Miami (OH)", "M-OH", "college-football", "football");
        home.location = Some("Miami (OH)".to_string());
        let mut away = support_team("Miami Hurricanes", "Miami", "MIA", "college-football", "football");
        away.location = Some("Miami".to_string());
        let event = support_event("cfb-miami", home, away, 1_767_000_000, "college-football", "football");
        assert_eq!(match_feed_team_capture("Miami (OH)", &event, &[]), Some(FeedSide::Home));
        assert_eq!(match_feed_team_capture("Miami", &event, &[]), Some(FeedSide::Away));

        let mut home = support_team("AC Milan", "Milan", "MIL", "ita.1", "soccer");
        home.location = Some("Milan".to_string());
        let mut away = support_team("FC Internazionale", "Inter", "INT", "ita.1", "soccer");
        away.location = Some("Milan".to_string());
        let event = support_event("ita-milan", home, away, 1_767_000_000, "ita.1", "soccer");
        assert_eq!(match_feed_team_capture("Milan", &event, &[]), None);
        assert_eq!(match_feed_team_capture("AC Milan", &event, &[]), Some(FeedSide::Home));
        assert_eq!(match_feed_team_capture("Inter", &event, &[]), Some(FeedSide::Away));
        assert_eq!(match_feed_team_capture("AC Milan Feed", &event, &[]), Some(FeedSide::Home));
    }

    #[test]
    fn custom_feed_team_patterns() {
        let event = nba_event();
        for pattern in [
            r"\((?P<feed_team>[A-Za-z]+) In-Arena\)",
            r"\(([A-Za-z]+) In-Arena\)",
            r"\((?<feed_team>[A-Za-z]+) In-Arena\)",
        ] {
            let config = CustomRegexConfig::default().with_feed_team(pattern);
            let options = ClassifyOptions::new(day()).with_custom_regex(&config);
            let classified = classify_stream("Rockets vs Thunder (Rockets In-Arena)", &options);
            assert_eq!(classified.feed_team_hint.as_deref(), Some("Rockets"), "{pattern}");
            assert_eq!(resolve_event_feed_side(&classified, &event, &[]), Some(FeedSide::Away), "{pattern}");
        }
        // Unknown capture returns None without falling through to the general rule.
        // Use a capture that names no team but sits beside a team feed mark.
        let config2 = CustomRegexConfig::default().with_feed_team(r"\[(?P<feed_team>[A-Z]+)\]");
        let options2 = ClassifyOptions::new(day()).with_custom_regex(&config2);
        let classified = classify_stream("Rockets vs Thunder [XYZ] (Rockets Feed)", &options2);
        assert_eq!(classified.feed_team_hint.as_deref(), Some("XYZ"));
        assert_eq!(resolve_event_feed_side(&classified, &event, &[]), None);
        // The full match is stripped from the text before team parsing.
        let config = CustomRegexConfig::default().with_feed_team(r"\((?P<feed_team>Thunder) In-Arena\)");
        let options = ClassifyOptions::new(day()).with_custom_regex(&config);
        let classified = classify_stream("Rockets vs Thunder (Thunder In-Arena)", &options);
        assert_eq!(classified.feed_team_hint.as_deref(), Some("Thunder"));
        assert_eq!(classified.team2.as_deref(), Some("Thunder"));
        assert!(!classified.feed_text.contains("In-Arena"), "{}", classified.feed_text);
    }
}
