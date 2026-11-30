//! Stream-name normalization.
//!
//! Provider stream names are dirty in predictable ways: double-encoded UTF-8,
//! a channel brand glued to the front, a live-status word in another language,
//! a date and kick-off clock riding along, city spellings the provider does not
//! use. Normalization repairs those before anything looks for a matchup
//! separator, and reports what it removed so the matcher can use the date, the
//! clock and the feed's timezone.
//!
//! Dates without a year are anchored to a reference day passed in by the
//! caller: the module never reads a system clock.

use crate::matching::constants;
use chrono::{Datelike, NaiveDate, NaiveTime};
use fancy_regex::{Captures, NoExpand, Regex, RegexBuilder};
use std::sync::OnceLock;

/// A bracket or bare video-resolution token (`1080p`, `4K`, `HD`).
pub const QUALITY_TOKEN: &str = r"(?:\d{3,4}[pi]|4k|uhd|fhd|hd|sd)";

/// A validated stream name and what normalization found in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedStream {
    /// The raw name as the provider published it.
    pub original: String,
    /// The cleaned text the classifier splits.
    pub normalized: String,
    /// The date the name states, if any.
    pub extracted_date: Option<NaiveDate>,
    /// Whether the date's format was declared (component groups, learned
    /// format) rather than guessed per string. A guessed date ranks candidates;
    /// a trusted one gates them.
    pub extracted_date_trusted: bool,
    /// The clock the name states, if any.
    pub extracted_time: Option<NaiveTime>,
    /// The IANA timezone of that clock, when the name names one.
    pub extracted_tz: Option<String>,
    /// The channel brand that was stripped from the front.
    pub provider_prefix: Option<String>,
}

impl NormalizedStream {
    fn empty(original: &str) -> Self {
        Self {
            original: original.to_string(),
            normalized: String::new(),
            extracted_date: None,
            extracted_date_trusted: true,
            extracted_time: None,
            extracted_tz: None,
            provider_prefix: None,
        }
    }
}

fn compile_ci(pattern: &str) -> Option<Regex> { RegexBuilder::new(pattern).case_insensitive(true).build().ok() }

/// Collapses every run of whitespace to one space and trims the ends.
fn collapse_whitespace(text: &str) -> String { text.split_whitespace().collect::<Vec<_>>().join(" ") }

// =============================================================================
// MOJIBAKE
// =============================================================================

/// Reverses a latin-1/UTF-8 round trip when that round trip is lossless.
///
/// `MÃ¼nchen` is UTF-8 read as latin-1. Encoding the broken text back to
/// latin-1 and decoding it as UTF-8 recovers it. The attempt is refused unless
/// it is provably safe: a character above U+00FF cannot have come from latin-1
/// bytes, and a replacement character means the recovery swallowed a byte.
fn try_fix_double_encoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    for character in text.chars() {
        let code = u32::from(character);
        if code > 0xFF {
            return None;
        }
        bytes.push(u8::try_from(code).ok()?);
    }
    let candidate = String::from_utf8(bytes).ok()?;
    if candidate.contains('\u{FFFD}') {
        return None;
    }
    Some(candidate)
}

/// Repairs double-encoded UTF-8, falling back to the hard-coded pair table when
/// the generic round trip changes nothing.
#[must_use]
pub fn fix_mojibake(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    match try_fix_double_encoded(text) {
        Some(fixed) if fixed != text => fixed,
        _ => {
            let mut fallback = text.to_string();
            for (broken, repaired) in constants::mojibake_patterns() {
                if fallback.contains(broken.as_str()) {
                    fallback = fallback.replace(broken.as_str(), repaired);
                }
            }
            fallback
        }
    }
}

// =============================================================================
// QUALITY TAGS, KICK-OFF SUFFIX
// =============================================================================

struct QualityPatterns {
    bracketed: Regex,
    bare_resolution: Regex,
}

fn quality_patterns() -> Option<&'static QualityPatterns> {
    static PATTERNS: OnceLock<Option<QualityPatterns>> = OnceLock::new();
    PATTERNS
        .get_or_init(|| {
            Some(QualityPatterns {
                bracketed: compile_ci(&format!(r"\s*[\(\[]\s*{QUALITY_TOKEN}\s*[\)\]]"))?,
                bare_resolution: compile_ci(r"\s*\b\d{3,4}[pi]\b")?,
            })
        })
        .as_ref()
}

/// Removes bracketed quality tags and bare resolution tokens anywhere.
///
/// A tag that sat in its own pipe segment (`... at Wagner | 1080p`) would leave
/// the pipe dangling, so empty segments are dropped too.
#[must_use]
pub fn strip_quality_tags(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let Some(patterns) = quality_patterns() else { return text.to_string() };
    let bracketed = patterns.bracketed.replace_all(text, " ");
    let bare = patterns.bare_resolution.replace_all(&bracketed, " ");
    if bare.as_ref() == text {
        return text.to_string();
    }
    let dropped_pipes = match dangling_pipe_pattern() {
        Some(pattern) => pattern.replace_all(&bare, " "),
        None => bare,
    };
    let leading_pipe = match leading_pipe_pattern() {
        Some(pattern) => pattern.replace_all(&dropped_pipes, ""),
        None => dropped_pipes,
    };
    collapse_whitespace(&leading_pipe)
}

fn dangling_pipe_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN.get_or_init(|| compile_ci(r"\s*\|(?=\s*(?:\||$))")).as_ref()
}

fn leading_pipe_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN.get_or_init(|| compile_ci(r"^\s*\|\s*")).as_ref()
}

/// Drops a trailing UK-guide kick-off clock (`: Kick-off 7.45pm`).
///
/// The clock must be present: a title that merely contains "Kick-off" keeps it.
#[must_use]
pub fn strip_kickoff_suffix(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        compile_ci(
            r"\s*(?:[:.]|[-–—]|\()\s*kick[\s-]?off\s+(?:\d{1,2}[.:]\d{2}\s*(?:[ap]\.?m\.?)?|\d{1,2}\s*[ap]\.?m\.?)(?:\s*(?:BST|GMT|UTC))?\s*\)?\s*$",
        )
    });
    match pattern {
        Some(regex) => regex.replace_all(text, "").into_owned(),
        None => text.to_string(),
    }
}

// =============================================================================
// PROVIDER AND LIVE-STATUS PREFIXES
// =============================================================================

/// Removes a leading channel brand. Returns the cleaned text and the brand.
#[must_use]
pub fn strip_provider_prefix(text: &str) -> (String, Option<String>) {
    if text.is_empty() {
        return (String::new(), None);
    }
    for prefix in constants::provider_prefixes() {
        let Some(head) = text.get(..prefix.len()) else { continue };
        if head.eq_ignore_ascii_case(prefix) {
            return (text[prefix.len()..].trim().to_string(), Some(prefix.trim().to_string()));
        }
    }
    (text.to_string(), None)
}

fn live_status_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            let alternation = constants::live_status_prefixes()
                .iter()
                .map(|word| fancy_regex::escape(word).into_owned())
                .collect::<Vec<_>>()
                .join("|");
            if alternation.is_empty() {
                return None;
            }
            compile_ci(&format!(r"^(?:{alternation})\b[\s:|–—-]*"))
        })
        .as_ref()
}

/// Removes a leading live-broadcast status word. Returns the cleaned text and
/// the word, including any separator noise it carried.
#[must_use]
pub fn strip_live_status_prefix(text: &str) -> (String, Option<String>) {
    if text.is_empty() {
        return (String::new(), None);
    }
    let Some(pattern) = live_status_pattern() else { return (text.to_string(), None) };
    let Ok(Some(found)) = pattern.find(text) else { return (text.to_string(), None) };
    let removed = text.get(..found.end()).map_or_else(String::new, |part| part.trim().to_string());
    let rest = text.get(found.end()..).unwrap_or_default().trim().to_string();
    (rest, Some(removed).filter(|value| !value.is_empty()))
}

// =============================================================================
// CITY TRANSLATIONS
// =============================================================================

/// Transliterates to ASCII, then maps native city spellings to English.
///
/// The stream side and the provider's team names both run through this, so the
/// two can never disagree about a city (`München` and `Munchen` both become
/// `Munich`).
#[must_use]
pub fn translate_cities(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = deunicode::deunicode(text);
    let lowered = result.to_lowercase();
    for (variant, pattern, english) in constants::city_patterns() {
        if lowered.contains(variant.as_str()) {
            result = pattern.replace_all(&result, NoExpand(english)).into_owned();
        }
    }
    result
}

// =============================================================================
// DATETIME EXTRACTION AND MASKING
// =============================================================================

const MONTH_NAMES: &str = r"Jan(?:uary)?|Feb(?:ruary)?|Mar(?:ch)?|Apr(?:il)?|May|Jun(?:e)?|Jul(?:y)?|Aug(?:ust)?|Sep(?:t(?:ember)?)?|Oct(?:ober)?|Nov(?:ember)?|Dec(?:ember)?";

const TZ_ABBREVS: &str = r"E[SD]?T|P[SD]?T|C[SD]?T|M[SD]?T|AK[SD]?T|H[AS]T|A[SD]T|N[SD]?T|GMT|UTC|Z|BST|WET|WEST|IST|CET|CEST|MET|MEST|EET|EEST|MSK|AE[SD]T|AC[SD]T|AW[SD]?T|AET|ACT|AWT|JST|KST|HKT|SGT|MYT|GST|BRT|BRST|ART|NZ[SD]?T|NZT|SAST";

/// Which date shape a pattern matched, which decides how the capture is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateKind {
    /// `2026-01-09`
    Iso,
    /// `12/31/25`, `12/31/2025`
    Numeric,
    /// `30 @ Jun`
    DayAtMonth,
    /// `1/17` — the year is inferred from the reference day.
    NoYear,
    /// `CAM 01 NOV 21`
    Cam,
    /// `31 Dec`, `31 December`
    DayMonth,
    /// `Dec 31`, `December 31`
    MonthDay,
}

struct DatePattern {
    regex: Regex,
    kind: DateKind,
}

struct DatetimePatterns {
    dates: Vec<DatePattern>,
    times: Vec<Regex>,
    tz_standalone: Regex,
    tz_abbreviation: Regex,
    catchup_start: Regex,
    catchup_stop: Regex,
}

impl DatetimePatterns {
    fn build() -> Option<Self> {
        let day_at_month = format!(
            r"\b(\d{{1,2}})(?:st|nd|rd|th)?\s*@\s*(?:{MONTH_NAMES})\b(?!\s+\d{{1,2}}(?:st|nd|rd|th)?\b(?!:|\s*[AaPp][Mm]\b))"
        );
        let cam = format!(
            r"\bCAM\s*\d+\s+(?P<cam_date>(?:{MONTH_NAMES})\s+(?:0?[1-9]|[12]\d|3[01])(?:st|nd|rd|th)?\b)(?!:|\s*[AaPp][Mm]\b)"
        );
        let day_month = format!(r"\b(\d{{1,2}})(?:st|nd|rd|th)?\s+(?:{MONTH_NAMES})\b");
        let month_day = format!(r"\b(?:{MONTH_NAMES})\s+(\d{{1,2}})(?:st|nd|rd|th)?(?!:)\b");
        let date_specs: [(&str, DateKind); 7] = [
            (r"\b(\d{4})[/\-](\d{1,2})[/\-](\d{1,2})\b", DateKind::Iso),
            (r"\b(\d{1,2})[/\-](\d{1,2})[/\-](\d{2,4})\b", DateKind::Numeric),
            (&day_at_month, DateKind::DayAtMonth),
            (r"\b(\d{1,2})[/\-](\d{1,2})\b", DateKind::NoYear),
            (&cam, DateKind::Cam),
            (&day_month, DateKind::DayMonth),
            (&month_day, DateKind::MonthDay),
        ];
        let dates = date_specs
            .into_iter()
            .filter_map(|(pattern, kind)| Some(DatePattern { regex: compile_ci(pattern)?, kind }))
            .collect();

        let time_with_zone = format!(r"\b(\d{{1,2}}):(\d{{2}})(?::(\d{{2}}))?\s*(AM|PM|am|pm)?\s*({TZ_ABBREVS})?\b");
        let time_bare = format!(r"\b(\d{{1,2}})\s*(AM|PM|am|pm)\s*({TZ_ABBREVS})?\b");
        let times = [time_with_zone, time_bare].into_iter().filter_map(|pattern| compile_ci(&pattern)).collect();

        Some(Self {
            dates,
            times,
            tz_standalone: compile_ci(&format!(r"\s*@?\s*\b({TZ_ABBREVS})\s*$"))?,
            tz_abbreviation: compile_ci(&format!(r"\b(?:{TZ_ABBREVS})\b"))?,
            catchup_start: compile_ci(r"\bstart\s*[:=]\s*(\d{4})-(\d{1,2})-(\d{1,2})[ T](\d{1,2}):(\d{2})(?::\d{2})?")?,
            catchup_stop: compile_ci(r"\bstop\s*[:=]\s*\d[\d/\-]*(?:[ T]\d{1,2}(?::\d{2}){0,2})?")?,
        })
    }
}

fn datetime_patterns() -> Option<&'static DatetimePatterns> {
    static PATTERNS: OnceLock<Option<DatetimePatterns>> = OnceLock::new();
    PATTERNS.get_or_init(DatetimePatterns::build).as_ref()
}

fn capture_u32(caps: &Captures<'_>, index: usize) -> Option<u32> { caps.get(index)?.as_str().parse().ok() }

fn first_day_number(text: &str) -> Option<u32> {
    let start = text.find(|character: char| character.is_ascii_digit())?;
    let digits: String = text[start..].chars().take(2).take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn infer_year_for_date(month: u32, day: u32, today: NaiveDate) -> Option<NaiveDate> {
    let candidate = NaiveDate::from_ymd_opt(today.year(), month, day)?;
    let days_ago = today.signed_duration_since(candidate).num_days();
    if days_ago > 180 {
        NaiveDate::from_ymd_opt(today.year() + 1, month, day)
    } else if days_ago < -180 {
        NaiveDate::from_ymd_opt(today.year() - 1, month, day)
    } else {
        Some(candidate)
    }
}

const MONTH_ABBREVIATIONS: [(&str, u32); 12] = [
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

fn parse_date_match(caps: &Captures<'_>, kind: DateKind, today: NaiveDate) -> Option<NaiveDate> {
    let text = match kind {
        DateKind::Cam => caps.name("cam_date").map_or_else(|| caps.get(0).map(|m| m.as_str()), |m| Some(m.as_str()))?,
        _ => caps.get(0)?.as_str(),
    };
    let lowered = text.to_lowercase();
    for (abbreviation, month) in MONTH_ABBREVIATIONS {
        if lowered.contains(abbreviation) {
            let day = first_day_number(text)?;
            return infer_year_for_date(month, day, today);
        }
    }
    match kind {
        DateKind::NoYear => {
            let month = capture_u32(caps, 1)?;
            let day = capture_u32(caps, 2)?;
            infer_year_for_date(month, day, today)
        }
        DateKind::Iso => {
            let year = capture_u32(caps, 1)?;
            let month = capture_u32(caps, 2)?;
            let day = capture_u32(caps, 3)?;
            NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)
        }
        DateKind::Numeric => {
            let month = capture_u32(caps, 1)?;
            let day = capture_u32(caps, 2)?;
            let mut year = i32::try_from(capture_u32(caps, 3)?).ok()?;
            if year < 100 {
                year += if year < 50 { 2000 } else { 1900 };
            }
            NaiveDate::from_ymd_opt(year, month, day)
        }
        DateKind::DayAtMonth | DateKind::Cam | DateKind::DayMonth | DateKind::MonthDay => None,
    }
}

fn parse_time_match(caps: &Captures<'_>) -> (Option<NaiveTime>, Option<String>) {
    let Some(hour) = capture_u32(caps, 1) else { return (None, None) };
    let mut hour = hour;
    let minute = capture_u32(caps, 2).unwrap_or(0);
    let mut am_pm: Option<String> = None;
    let mut zone: Option<String> = None;
    for index in 1..caps.len() {
        let Some(group) = caps.get(index) else { continue };
        let value = group.as_str().to_uppercase();
        if value == "AM" || value == "PM" {
            am_pm = Some(value);
        } else if let Some(iana) = constants::timezone_name(&value) {
            zone = Some(iana.to_string());
        }
    }
    match am_pm.as_deref() {
        Some("PM") if hour < 12 => hour += 12,
        Some("AM") if hour == 12 => hour = 0,
        _ => {}
    }
    (NaiveTime::from_hms_opt(hour, minute, 0), zone)
}

/// Extracts the date, clock and timezone a stream name carries and masks the
/// date/time patterns so they cannot be mistaken for a matchup separator.
#[must_use]
pub fn extract_and_mask_datetime(
    text: &str,
    today: NaiveDate,
) -> (String, Option<NaiveDate>, Option<NaiveTime>, Option<String>) {
    if text.is_empty() {
        return (String::new(), None, None, None);
    }
    let Some(patterns) = datetime_patterns() else { return (text.to_string(), None, None, None) };

    let mut result = text.replace(['\u{2014}', '\u{2013}'], " ");
    let mut extracted_date = None;
    let mut extracted_time = None;
    let mut extracted_tz = None;

    // Catch-up metadata: the start timestamp is the stream's own date/time, and
    // the whole labelled tail (start and stop) is removed.
    if let Ok(Some(captures)) = patterns.catchup_start.captures(&result) {
        let parts: Vec<u32> = (1..=5).filter_map(|index| capture_u32(&captures, index)).collect();
        if let [year, month, day, hour, minute] = parts.as_slice() {
            let date = i32::try_from(*year).ok().and_then(|year| NaiveDate::from_ymd_opt(year, *month, *day));
            let time = NaiveTime::from_hms_opt(*hour, *minute, 0);
            if let (Some(date), Some(time)) = (date, time) {
                extracted_date = Some(date);
                extracted_time = Some(time);
            }
        }
        result = patterns.catchup_start.replace_all(&result, " ").into_owned();
    }
    result = patterns.catchup_stop.replace_all(&result, " ").into_owned();

    for pattern in &patterns.dates {
        let Ok(Some(captures)) = pattern.regex.captures(&result) else { continue };
        if extracted_date.is_none() {
            extracted_date = parse_date_match(&captures, pattern.kind, today);
        }
        result = pattern.regex.replacen(&result, 1, " DATE_MASK ").into_owned();
        break;
    }

    for pattern in &patterns.times {
        let Ok(Some(captures)) = pattern.captures(&result) else { continue };
        let (parsed_time, parsed_zone) = parse_time_match(&captures);
        if extracted_time.is_none() {
            extracted_time = parsed_time;
        }
        extracted_tz = extracted_tz.or(parsed_zone);
        result = pattern.replacen(&result, 1, " TIME_MASK ").into_owned();
        break;
    }

    if extracted_tz.is_none() {
        if let Ok(Some(captures)) = patterns.tz_standalone.captures(&result) {
            if let Some(abbreviation) = captures.get(1) {
                extracted_tz = constants::timezone_name(&abbreviation.as_str().to_uppercase()).map(str::to_string);
            }
            result = patterns.tz_standalone.replace_all(&result, "").into_owned();
        }
    }

    (collapse_whitespace(&result), extracted_date, extracted_time, extracted_tz)
}

/// Whether the right side of a candidate separator holds no team or venue
/// material — only date, clock and timezone.
///
/// A separator whose right side is a timestamp is not a matchup separator:
/// `Court 8 @ Sep 10 10:00AM ET` has no second team, so the `@` must not win
/// the separator scan.
#[must_use]
pub fn is_datetime_tail(text: &str) -> bool {
    if text.trim().is_empty() {
        return true;
    }
    let Some(patterns) = datetime_patterns() else { return false };
    let mut result = text.replace(['\u{2014}', '\u{2013}'], " ");
    static MASK_WORD: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(mask_word) = MASK_WORD.get_or_init(|| compile_ci(r"\b(?:DATE|TIME)_MASK\b")).as_ref() {
        result = mask_word.replace_all(&result, " ").into_owned();
    }
    for pattern in &patterns.dates {
        result = pattern.regex.replace_all(&result, " ").into_owned();
    }
    for pattern in &patterns.times {
        result = pattern.replace_all(&result, " ").into_owned();
    }
    result = patterns.tz_abbreviation.replace_all(&result, " ").into_owned();
    !result.chars().any(|character| character.is_ascii_alphanumeric())
}

// =============================================================================
// NORMALIZATION PIPELINE
// =============================================================================

fn language_prefix_pattern() -> Option<&'static Regex> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    PATTERN.get_or_init(|| compile_ci(r"\ben\s+espa[ñn]ol\s*[-–:]\s*")).as_ref()
}

/// The full normalization pipeline.
///
/// `today` anchors dates that omit a year. The returned text has mojibake
/// repaired, the channel brand and live-status word removed, quality tags and
/// a trailing kick-off clock dropped, cities translated and the date, clock and
/// timezone extracted and masked.
#[must_use]
pub fn normalize_stream(stream_name: &str, today: NaiveDate) -> NormalizedStream {
    if stream_name.is_empty() {
        return NormalizedStream::empty(stream_name);
    }
    static NEWLINES: OnceLock<Option<Regex>> = OnceLock::new();
    let mut text = stream_name.to_string();
    if let Some(newlines) = NEWLINES.get_or_init(|| compile_ci(r"[\r\n]+")).as_ref() {
        text = newlines.replace_all(&text, " ").into_owned();
    }
    text = fix_mojibake(&text);

    let mut provider_prefix = None;
    for _ in 0..3 {
        let (cleaned, found_provider) = strip_provider_prefix(&text);
        text = cleaned;
        let stripped_provider = found_provider.is_some();
        if provider_prefix.is_none() {
            provider_prefix = found_provider;
        }
        let (cleaned, found_live) = strip_live_status_prefix(&text);
        text = cleaned;
        if !stripped_provider && found_live.is_none() {
            break;
        }
    }

    text = strip_quality_tags(&text);
    if let Some(language) = language_prefix_pattern() {
        text = language.replace_all(&text, "").into_owned();
    }
    text = strip_kickoff_suffix(&text);
    text = translate_cities(&text);
    let (masked, extracted_date, extracted_time, extracted_tz) = extract_and_mask_datetime(&text, today);

    NormalizedStream {
        original: stream_name.to_string(),
        normalized: collapse_whitespace(&masked),
        extracted_date,
        extracted_date_trusted: true,
        extracted_time,
        extracted_tz,
        provider_prefix,
    }
}

/// Normalization for comparison: transliterate, translate cities, lowercase,
/// strip broadcast networks, apostrophes and punctuation.
#[must_use]
pub fn normalize_for_matching(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = translate_cities(text).to_lowercase();
    if let Some(networks) = constants::broadcast_network_pattern() {
        result = networks.replace_all(&result, " ").into_owned();
    }
    result = result.replace(['\'', '`'], "");
    result = strip_non_word(&result);
    collapse_whitespace(&result)
}

/// The provider-name normalizer: the same shape as [`normalize_for_matching`]
/// without the network list, so the two agree wherever both are applied.
#[must_use]
pub fn normalize_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut result = translate_cities(text).to_lowercase().trim().to_string();
    result = result.replace(['\'', '`'], "");
    result = strip_non_word(&result);
    collapse_whitespace(&result)
}

fn strip_non_word(text: &str) -> String {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    match PATTERN.get_or_init(|| compile_ci(r"[^\w\s]")) {
        Some(regex) => regex.replace_all(text, " ").into_owned(),
        None => text.to_string(),
    }
}
