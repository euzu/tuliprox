//! Defaults and typed views of the plugin settings (`config-schema.json`).
//!
//! The struct itself lives in `lib.rs`, inside the `#[tuliprox_plugin]` module,
//! because the generated default `lifecycle` parses it at `init`. The complex
//! sections (`sources`, `lifecycle`, `numbering`, `templates`, `filler`, ...)
//! are kept as raw JSON there and parsed here, field by field: an unknown or
//! mistyped value logs a warning and falls back to its default instead of
//! aborting the instance.

use crate::{
    lifecycle::{
        ordering::OrderingRule, timing::LeagueCreateOverride, CreateTiming, DeleteTiming, DuplicateMode,
        ExceptionKeyword, FeedLabelStyle, FeedSeparationSettings, GroupSettings, LifecycleSettings, OrderingSettings,
        TemplateAssignment, TimingSettings, UnlabeledStreams,
    },
    matching::classifier::CustomRegexConfig,
    numbering::{
        normalize_keyword, normalize_segments, validate_pin, ChannelKind, ChannelOrderMode, NumberingPin,
        NumberingSettings, PinScope, PriorityScope, PriorityTeam, StabilityMode, MAX_CHANNEL,
    },
    team::{
        channel_id,
        config::{TeamLifecycle, TeamMode, TeamSettings},
    },
    templates::{context::RenderSettings, model::Template, naming::MatchupOrder},
    time, Settings,
};
use chrono_tz::Tz;
use fancy_regex::Regex;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tuliprox_plugin_sdk::prelude::*;

/// Where the ESPN site API lives.
pub const DEFAULT_ESPN_BASE_URL: &str = "https://site.api.espn.com/apis/site/v2/sports";
/// Where the OpenLigaDB REST API lives.
pub const DEFAULT_OPENLIGADB_BASE_URL: &str = "https://api.openligadb.de";
/// Where the Jolpica-F1 Ergast-compatible API lives.
pub const DEFAULT_JOLPICA_BASE_URL: &str = "https://api.jolpi.ca/ergast/f1";
/// Where the TheSportsDB JSON API lives (below `/{key}/`).
pub const DEFAULT_THESPORTSDB_BASE_URL: &str = "https://www.thesportsdb.com/api/v1/json";
/// Free-tier TheSportsDB API key used when none is configured.
pub const DEFAULT_THESPORTSDB_API_KEY: &str = "123";
/// Where the MLB Stats API lives.
pub const DEFAULT_MLBSTATS_BASE_URL: &str = "https://statsapi.mlb.com/api/v1";
/// Where the HockeyTech feed lives.
pub const DEFAULT_HOCKEYTECH_BASE_URL: &str = "https://lscluster.hockeytech.com/feed";
/// Where the NASCAR schedule feed lives.
pub const DEFAULT_NASCAR_BASE_URL: &str = "https://cf.nascar.com/cacher";
/// Where the Squiggle API lives.
pub const DEFAULT_SQUIGGLE_BASE_URL: &str = "https://api.squiggle.com.au";
/// Where the Bell Media TSN widget API lives.
pub const DEFAULT_BELLMEDIA_BASE_URL: &str = "https://next-gen.sports.bellmedia.ca/v2";
pub const DEFAULT_DAYS_AHEAD: u32 = 3;
/// The narrowest and widest lookahead: a run fetches at most `days_ahead + 2` days
/// per league.
pub const MIN_DAYS_AHEAD: u32 = 1;
pub const MAX_DAYS_AHEAD: u32 = 14;
/// Most leagues one configuration may track; bounds the requests of one run.
pub const MAX_LEAGUES: usize = 40;
/// Most team channels one configuration may carry; bounds one reconcile run.
pub const MAX_TEAMS: usize = 200;
/// Days of team schedules to keep after today, and their bounds.
pub const DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD: u32 = 30;
pub const MIN_TEAM_SCHEDULE_DAYS_AHEAD: u32 = 1;
pub const MAX_TEAM_SCHEDULE_DAYS_AHEAD: u32 = 365;

/// The default channel group: sport, then league.
pub const DEFAULT_CHANNEL_GROUP: &str = "{sport} | {league}";

/// The template an event no assignment names is rendered with.
pub const DEFAULT_EVENT_TEMPLATE: &str = "Default Event (Starter)";

pub fn default_days_ahead() -> u32 { DEFAULT_DAYS_AHEAD }

pub fn default_timezone() -> String { time::DEFAULT_TZ.to_string() }

pub fn default_espn_base_url() -> String { DEFAULT_ESPN_BASE_URL.to_string() }

pub fn default_openligadb_base_url() -> String { DEFAULT_OPENLIGADB_BASE_URL.to_string() }

pub fn default_jolpica_base_url() -> String { DEFAULT_JOLPICA_BASE_URL.to_string() }

pub fn default_thesportsdb_base_url() -> String { DEFAULT_THESPORTSDB_BASE_URL.to_string() }

pub fn default_thesportsdb_api_key() -> String { DEFAULT_THESPORTSDB_API_KEY.to_string() }

pub fn default_mlbstats_base_url() -> String { DEFAULT_MLBSTATS_BASE_URL.to_string() }

pub fn default_hockeytech_base_url() -> String { DEFAULT_HOCKEYTECH_BASE_URL.to_string() }

pub fn default_nascar_base_url() -> String { DEFAULT_NASCAR_BASE_URL.to_string() }

pub fn default_squiggle_base_url() -> String { DEFAULT_SQUIGGLE_BASE_URL.to_string() }

pub fn default_bellmedia_base_url() -> String { DEFAULT_BELLMEDIA_BASE_URL.to_string() }

pub fn default_team_schedule_days_ahead() -> u32 { DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD }

pub fn default_channel_id_format() -> String { channel_id::DEFAULT_FORMAT.to_string() }

/// Logos are fetched through the host image cache by default.
pub fn default_cache_logos() -> bool { true }

// =============================================================================
// LENIENT PARSING HELPERS
// =============================================================================

/// Deserializers for the typed top-level fields. A value of the wrong type logs
/// a warning and reads as its default, so a bad `config.yml` edit never
/// disables the instance.
///
/// A string that falls back to an empty string when the value is not one.
pub fn lenient_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = Value::deserialize(deserializer) else { return Ok(String::new()) };
    Ok(match value {
        Value::Null => String::new(),
        Value::String(text) => text,
        other => {
            warn!("a settings string reads `{other}`, using the default");
            String::new()
        }
    })
}

/// A credential string that falls back to an empty string when mistyped,
/// without logging the value itself.
pub fn lenient_secret_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = Value::deserialize(deserializer) else { return Ok(String::new()) };
    Ok(match value {
        Value::Null => String::new(),
        Value::String(text) => text,
        _ => {
            warn!("a secret settings string has an unexpected type, using the default");
            String::new()
        }
    })
}

/// A `u32` that falls back to [`DEFAULT_DAYS_AHEAD`] when the value is not a number.
pub fn lenient_u32<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    lenient_u32_or(deserializer, DEFAULT_DAYS_AHEAD)
}

/// A `u32` that falls back to [`DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD`] when the value
/// is not a number.
pub fn lenient_team_schedule_days_ahead<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    lenient_u32_or(deserializer, DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD)
}

/// A `u32` that falls back to `fallback` when the value is not a number. Every
/// numeric field carries its own default: one shared fallback would silently
/// narrow or widen a field that the schema default sets otherwise.
fn lenient_u32_or<'de, D>(deserializer: D, fallback: u32) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = Value::deserialize(deserializer) else { return Ok(fallback) };
    Ok(integer(&value).and_then(|number| u32::try_from(number).ok()).unwrap_or_else(|| {
        if !value.is_null() {
            warn!("a settings number reads `{value}`, using the default");
        }
        fallback
    }))
}

/// A `Vec<String>` that accepts a single string too, and reads as empty
/// otherwise.
pub fn lenient_strings<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let Ok(value) = Value::deserialize(deserializer) else { return Ok(Vec::new()) };
    Ok(string_list(&value).unwrap_or_else(|| {
        if !value.is_null() {
            warn!("a settings list reads `{value}`, using the default");
        }
        Vec::new()
    }))
}

fn integer(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_u64() {
        return i64::try_from(number).ok();
    }
    if let Some(number) = value.as_f64() {
        if number.is_finite() && number.fract() == 0.0 && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
            return Some(number as i64);
        }
        return None;
    }
    value.as_str().and_then(|text| text.trim().parse::<i64>().ok())
}

fn number(value: &Value) -> Option<f64> {
    if let Some(found) = value.as_f64() {
        return found.is_finite().then_some(found);
    }
    value.as_str().and_then(|text| text.trim().parse::<f64>().ok()).filter(|found| found.is_finite())
}

fn boolean(value: &Value) -> Option<bool> {
    if let Some(flag) = value.as_bool() {
        return Some(flag);
    }
    match value.as_str().map(|text| text.trim().to_ascii_lowercase()) {
        Some(text) if ["true", "yes", "on", "1"].contains(&text.as_str()) => Some(true),
        Some(text) if ["false", "no", "off", "0"].contains(&text.as_str()) => Some(false),
        _ => None,
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(single) => Some(vec![single.clone()]),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(item.as_str()?.to_string());
            }
            Some(out)
        }
        _ => None,
    }
}

const NULL_VALUE: Value = Value::Null;

/// A settings object with lenient per-field reads. A field that is present but
/// has the wrong type logs a warning and reads as its default.
struct Section<'a> {
    name: String,
    value: &'a Value,
}

impl<'a> Section<'a> {
    fn of(value: &'a Value, name: impl Into<String>) -> Self {
        let name = name.into();
        if !value.is_null() && !value.is_object() {
            warn!("settings.{name} must be an object, using its defaults");
        }
        Self { name, value }
    }

    fn map(&self) -> Option<&'a Map<String, Value>> { self.value.as_object() }

    fn raw(&self) -> &'a Value { self.value }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.map().and_then(|map| map.get(key)).filter(|value| !value.is_null())
    }

    fn sub(&self, key: &str) -> Section<'a> {
        Section::of(self.get(key).unwrap_or(&NULL_VALUE), format!("{}.{key}", self.name))
    }

    fn warn_type(&self, key: &str, expected: &str) {
        warn!("settings.{}.{key} must be {expected}, using its default", self.name);
    }

    fn i64(&self, key: &str, fallback: i64) -> i64 {
        match self.get(key) {
            None => fallback,
            Some(value) => integer(value).unwrap_or_else(|| {
                self.warn_type(key, "an integer");
                fallback
            }),
        }
    }

    fn u32(&self, key: &str, fallback: u32) -> u32 {
        match self.get(key) {
            None => fallback,
            Some(value) => integer(value).and_then(|found| u32::try_from(found).ok()).unwrap_or_else(|| {
                self.warn_type(key, "a non-negative integer");
                fallback
            }),
        }
    }

    fn f64(&self, key: &str, fallback: f64) -> f64 {
        match self.get(key) {
            None => fallback,
            Some(value) => number(value).unwrap_or_else(|| {
                self.warn_type(key, "a number");
                fallback
            }),
        }
    }

    fn bool(&self, key: &str, fallback: bool) -> bool {
        match self.get(key) {
            None => fallback,
            Some(value) => boolean(value).unwrap_or_else(|| {
                self.warn_type(key, "a boolean");
                fallback
            }),
        }
    }

    fn string(&self, key: &str, fallback: &str) -> String {
        match self.get(key) {
            None => fallback.to_string(),
            Some(value) => value.as_str().map_or_else(
                || {
                    self.warn_type(key, "a string");
                    fallback.to_string()
                },
                str::to_string,
            ),
        }
    }

    fn opt_string(&self, key: &str) -> Option<String> {
        match self.get(key) {
            None => None,
            Some(value) => value.as_str().map(str::to_string).or_else(|| {
                self.warn_type(key, "a string");
                None
            }),
        }
    }

    fn strings(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            None => Vec::new(),
            Some(value) => string_list(value).unwrap_or_else(|| {
                self.warn_type(key, "a list of strings");
                Vec::new()
            }),
        }
    }

    fn objects(&self, key: &str) -> Vec<Section<'a>> {
        let Some(value) = self.get(key) else { return Vec::new() };
        object_array(value, &format!("{}.{key}", self.name))
    }

    fn i64_map(&self, key: &str) -> BTreeMap<String, i64> {
        let mut out = BTreeMap::new();
        let Some(value) = self.get(key) else { return out };
        let Some(map) = value.as_object() else {
            self.warn_type(key, "an object of integers");
            return out;
        };
        for (name, entry) in map {
            match integer(entry) {
                Some(found) => {
                    out.insert(name.trim().to_string(), found);
                }
                None => warn!("settings.{}.{key}.{name} must be an integer, skipping it", self.name),
            }
        }
        out
    }

    fn f64_map(&self, key: &str) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        let Some(value) = self.get(key) else { return out };
        let Some(map) = value.as_object() else {
            self.warn_type(key, "an object of numbers");
            return out;
        };
        for (name, entry) in map {
            match number(entry) {
                Some(found) if found > 0.0 => {
                    out.insert(name.trim().to_ascii_lowercase(), found);
                }
                _ => warn!("settings.{}.{key}.{name} must be a positive number, skipping it", self.name),
            }
        }
        out
    }
}

fn object_array<'a>(value: &'a Value, name: &str) -> Vec<Section<'a>> {
    let Some(items) = value.as_array() else {
        if !value.is_null() {
            warn!("settings.{name} must be a list of objects, using its defaults");
        }
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            if item.is_object() {
                Some(Section::of(item, format!("{name}[{index}]")))
            } else {
                warn!("settings.{name}[{index}] must be an object, skipping it");
                None
            }
        })
        .collect()
}

// =============================================================================
// SOURCES
// =============================================================================

/// A compiled list of regular expressions. An invalid pattern is logged and
/// dropped; the rest keep working.
#[derive(Debug, Clone, Default)]
pub struct RegexList {
    patterns: Vec<String>,
    compiled: Vec<Regex>,
}

impl RegexList {
    /// Compiles `values`, naming them `label` in warnings.
    #[must_use]
    pub fn parse(values: Vec<String>, label: &str) -> Self {
        let mut patterns = Vec::new();
        let mut compiled = Vec::new();
        for pattern in values {
            let pattern = pattern.trim().to_string();
            if pattern.is_empty() {
                continue;
            }
            match Regex::new(&pattern) {
                Ok(regex) => {
                    patterns.push(pattern);
                    compiled.push(regex);
                }
                Err(err) => warn!("settings.{label}: `{pattern}` is not a valid regex, skipping it: {err}"),
            }
        }
        Self { patterns, compiled }
    }

    /// Whether no usable pattern is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.patterns.is_empty() }

    /// The source texts of the compiled patterns.
    #[must_use]
    pub fn patterns(&self) -> &[String] { &self.patterns }

    /// Whether any pattern matches `text` (an unanchored search).
    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        self.compiled.iter().any(|regex| regex.is_match(text).unwrap_or(false))
    }
}

/// One configured source: an input, the groups it scans, and the stream-name
/// filters and league scope that narrow the scan.
#[derive(Debug, Clone)]
pub struct SourceSettings {
    /// The tuliprox input name.
    pub input: String,
    /// Provider group names to scan; empty scans every group.
    pub groups: RegexList,
    /// Stream names to keep; empty keeps every live stream of the groups.
    pub include: RegexList,
    /// Stream names to drop.
    pub exclude: RegexList,
    /// Linear channels: their guide titles are matched instead of their names.
    /// Empty turns this off.
    pub linear: RegexList,
    /// The leagues this source matches against; empty uses the global list.
    pub leagues: Vec<String>,
    /// Per-source extraction patterns for the classifier.
    pub custom_regex: CustomRegexConfig,
}

impl SourceSettings {
    /// Whether `group` is one the source scans.
    #[must_use]
    pub fn allows_group(&self, group: &str) -> bool { self.groups.is_empty() || self.groups.matches(group) }

    /// Whether the stream is a linear channel, matched by its guide.
    #[must_use]
    pub fn is_linear(&self, name: &str) -> bool { self.linear.matches(name) }

    /// Whether a stream name passes the include/exclude filters.
    #[must_use]
    pub fn allows_name(&self, name: &str) -> bool {
        (self.include.is_empty() || self.include.matches(name)) && !self.exclude.matches(name)
    }
}

/// The custom extraction patterns a source may carry, read from the flat keys
/// (`teams`, `date`, ...) and from a nested `custom_regex` object.
fn parse_custom_regex(section: &Section<'_>) -> CustomRegexConfig {
    let nested = section.sub("custom_regex");
    type Builder = fn(CustomRegexConfig, &str) -> CustomRegexConfig;
    let builders: [(&str, Builder); 9] = [
        ("teams", CustomRegexConfig::with_teams),
        ("date", CustomRegexConfig::with_date),
        ("month", CustomRegexConfig::with_month),
        ("day", CustomRegexConfig::with_day),
        ("time", CustomRegexConfig::with_time),
        ("league", CustomRegexConfig::with_league),
        ("fighters", CustomRegexConfig::with_fighters),
        ("event_name", CustomRegexConfig::with_event_name),
        ("feed_team", CustomRegexConfig::with_feed_team),
    ];
    let mut config = CustomRegexConfig::default();
    for (key, apply) in builders {
        let pattern = nested.opt_string(key).or_else(|| section.opt_string(key));
        if let Some(pattern) = pattern {
            let pattern = pattern.trim().to_string();
            if !pattern.is_empty() {
                config = apply(config, &pattern);
            }
        }
    }
    config
}

/// The configured sources, in configuration order.
#[must_use]
pub fn parse_sources(value: &Value) -> Vec<SourceSettings> {
    let mut sources = Vec::new();
    for section in object_array(value, "sources") {
        let input = section.string("input", "");
        if input.trim().is_empty() {
            warn!("settings.{} has no `input`, skipping it", section.name);
            continue;
        }
        sources.push(SourceSettings {
            input: input.trim().to_string(),
            groups: RegexList::parse(section.strings("groups"), &format!("{}.groups", section.name)),
            include: RegexList::parse(section.strings("include"), &format!("{}.include", section.name)),
            exclude: RegexList::parse(section.strings("exclude"), &format!("{}.exclude", section.name)),
            linear: RegexList::parse(section.strings("linear"), &format!("{}.linear", section.name)),
            leagues: normalize_codes(&section.strings("leagues")),
            custom_regex: parse_custom_regex(&section),
        });
    }
    sources
}

// =============================================================================
// LIFECYCLE
// =============================================================================

fn parse_create_timing(value: &str, label: &str) -> CreateTiming {
    match value.trim().to_ascii_lowercase().as_str() {
        "same_day" | "sameday" | "same-day" => CreateTiming::SameDay,
        "before_event" | "beforeevent" | "before-event" => CreateTiming::BeforeEvent,
        "" => CreateTiming::default(),
        other => {
            warn!("settings.{label}: `{other}` is not a create timing, using the default");
            CreateTiming::default()
        }
    }
}

fn parse_delete_timing(value: &str, label: &str) -> DeleteTiming {
    match value.trim().to_ascii_lowercase().as_str() {
        "same_day" | "sameday" | "same-day" => DeleteTiming::SameDay,
        "after_event" | "afterevent" | "after-event" => DeleteTiming::AfterEvent,
        "" => DeleteTiming::default(),
        other => {
            warn!("settings.{label}: `{other}` is not a delete timing, using the default");
            DeleteTiming::default()
        }
    }
}

fn parse_duplicate_mode(value: &str, label: &str, fallback: DuplicateMode) -> DuplicateMode {
    if value.trim().is_empty() {
        return fallback;
    }
    DuplicateMode::parse(value).unwrap_or_else(|| {
        warn!("settings.{label}: `{value}` is not a duplicate mode, using {}", fallback.as_str());
        fallback
    })
}

fn parse_keyword(section: &Section<'_>) -> Option<ExceptionKeyword> {
    let label = section.string("label", "");
    if label.trim().is_empty() {
        warn!("settings.{} has no `label`, skipping it", section.name);
        return None;
    }
    Some(ExceptionKeyword {
        label: label.trim().to_string(),
        terms: section.strings("terms"),
        stream_pattern: section.opt_string("stream_pattern"),
        group_pattern: section.opt_string("group_pattern"),
        group_names: section.strings("group_names"),
        stream_keys: section.strings("stream_keys"),
        behavior: parse_duplicate_mode(
            &section.string("behavior", "consolidate"),
            &format!("{}.behavior", section.name),
            DuplicateMode::Consolidate,
        ),
        sort_order: section.i64("sort_order", 0),
        enabled: section.bool("enabled", true),
    })
}

fn parse_feed_separation(value: &Value) -> FeedSeparationSettings {
    let section = Section::of(value, "lifecycle.feed_separation");
    let label_style = match section.string("label_style", "team_name").trim().to_ascii_lowercase().as_str() {
        "short_name" => FeedLabelStyle::ShortName,
        "home_away" => FeedLabelStyle::HomeAway,
        "team_name" | "" => FeedLabelStyle::TeamName,
        other => {
            warn!("settings.lifecycle.feed_separation.label_style: `{other}` is unknown, using `team_name`");
            FeedLabelStyle::TeamName
        }
    };
    let unlabeled = match section.string("unlabeled", "separate").trim().to_ascii_lowercase().as_str() {
        "ignore" => UnlabeledStreams::Ignore,
        "separate" | "" => UnlabeledStreams::Separate,
        other => {
            warn!("settings.lifecycle.feed_separation.unlabeled: `{other}` is unknown, using `separate`");
            UnlabeledStreams::Separate
        }
    };
    FeedSeparationSettings {
        enabled: section.bool("enabled", false),
        sports: section.strings("sports").iter().map(|sport| sport.trim().to_ascii_lowercase()).collect(),
        label_style,
        unlabeled,
        home_terms: section
            .strings("home_terms")
            .iter()
            .map(|term| term.trim().to_string())
            .filter(|term| !term.is_empty())
            .collect(),
        away_terms: section
            .strings("away_terms")
            .iter()
            .map(|term| term.trim().to_string())
            .filter(|term| !term.is_empty())
            .collect(),
    }
}

fn parse_ordering(value: &Value) -> OrderingSettings {
    let section = Section::of(value, "lifecycle.ordering");
    let mut rules = Vec::new();
    match section.get("rules") {
        None => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                match serde_json::from_value::<OrderingRule>(item.clone()) {
                    Ok(rule) => rules.push(rule),
                    Err(err) => warn!("settings.lifecycle.ordering.rules[{index}] is invalid, skipping it: {err}"),
                }
            }
        }
        Some(_) => warn!("settings.lifecycle.ordering.rules must be a list, using none"),
    }
    OrderingSettings { rules, pin_top_stream_while_live: section.bool("pin_top_stream_while_live", true) }
}

fn parse_timing(value: &Value, base_timezone: &str) -> TimingSettings {
    let section = Section::of(value, "lifecycle");
    let base = TimingSettings::default();
    let duration = section.f64("default_duration_hours", base.default_duration_hours);
    if duration <= 0.0 {
        warn!("settings.lifecycle.default_duration_hours must be positive, using the default");
    }
    let mut league_create_overrides = BTreeMap::new();
    if let Some(map) = section.sub("league_overrides").map() {
        for league in map.keys() {
            let entry = section.sub("league_overrides").sub(league);
            let create = parse_create_timing(&entry.string("create", "same_day"), &format!("{}.create", entry.name));
            let buffer =
                entry.get("pre_buffer_minutes").and_then(integer).filter(|minutes| (0..=20_160).contains(minutes));
            if entry.get("delete").is_some() {
                warn!("settings.{}.delete is not supported, delete timing is global", entry.name);
            }
            league_create_overrides.insert(
                league.trim().to_ascii_lowercase(),
                LeagueCreateOverride { timing: create, buffer_minutes: buffer },
            );
        }
    }
    let timezone = match section.string("timezone", "") {
        configured if configured.trim().is_empty() => base_timezone.to_string(),
        configured => configured,
    };
    TimingSettings {
        create: parse_create_timing(&section.string("create", "same_day"), "lifecycle.create"),
        delete: parse_delete_timing(&section.string("delete", "same_day"), "lifecycle.delete"),
        pre_buffer_minutes: section.i64("pre_buffer_minutes", base.pre_buffer_minutes).clamp(0, 20_160),
        post_buffer_minutes: section.i64("post_buffer_minutes", base.post_buffer_minutes).clamp(0, 20_160),
        default_duration_hours: if duration > 0.0 { duration } else { base.default_duration_hours },
        sport_durations: section.f64_map("sport_durations"),
        include_final_events: section.bool("include_final_events", false),
        create_postponed: section.bool("create_postponed", true),
        league_create_overrides,
        timezone,
    }
}

/// The lifecycle configuration: timing, consolidation, keywords, feed
/// separation, ordering and channel groups. A section value is the raw
/// `lifecycle` object; `None`/null reads the defaults.
#[must_use]
pub fn parse_lifecycle(
    value: &Value,
    base_timezone: &str,
    group: GroupSettings,
    numbering: NumberingSettings,
    templates: &PluginTemplates,
) -> LifecycleSettings {
    let section = Section::of(value, "lifecycle");
    let mode_text = section
        .opt_string("duplicate_mode")
        .or_else(|| section.opt_string("consolidation_mode"))
        .unwrap_or_else(|| "consolidate".to_string());
    let mut race_feed_keywords: BTreeMap<String, Vec<ExceptionKeyword>> = BTreeMap::new();
    if let Some(map) = section.sub("race_feed_keywords").map() {
        for (league, keywords) in map {
            let label = format!("lifecycle.race_feed_keywords.{league}");
            let entries: Vec<ExceptionKeyword> =
                object_array(keywords, &label).iter().filter_map(parse_keyword).collect();
            if !entries.is_empty() {
                race_feed_keywords.insert(league.trim().to_ascii_lowercase(), entries);
            }
        }
    }
    LifecycleSettings {
        timing: parse_timing(value, base_timezone),
        duplicate_mode: parse_duplicate_mode(&mode_text, "lifecycle.duplicate_mode", DuplicateMode::Consolidate),
        keywords: section.objects("keywords").iter().filter_map(parse_keyword).collect(),
        race_feed_keywords,
        feed_separation: parse_feed_separation(section.get("feed_separation").unwrap_or(&NULL_VALUE)),
        ordering: parse_ordering(section.get("ordering").unwrap_or(&NULL_VALUE)),
        group,
        numbering,
        templates: templates.items.clone(),
        template_assignments: templates.assignments.clone(),
        template_fallback: templates.fallback.clone(),
        untagged_keyword_label: section.opt_string("untagged_keyword_label"),
    }
}

// =============================================================================
// NUMBERING
// =============================================================================

fn parse_pin_scope(value: &str, label: &str) -> PinScope {
    match value.trim().to_ascii_lowercase().as_str() {
        "team" => PinScope::Team,
        "sport" => PinScope::Sport,
        "league" | "" => PinScope::League,
        other => {
            warn!("settings.{label}: `{other}` is not a pin scope, using `league`");
            PinScope::League
        }
    }
}

fn parse_priority_scope(value: &str, label: &str) -> PriorityScope {
    match value.trim().to_ascii_lowercase().as_str() {
        "all" => PriorityScope::All,
        "sport" => PriorityScope::Sport,
        "league" | "" => PriorityScope::League,
        other => {
            warn!("settings.{label}: `{other}` is not a priority scope, using `league`");
            PriorityScope::League
        }
    }
}

fn parse_channel_kind(value: &str) -> Option<ChannelKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "team" => Some(ChannelKind::Team),
        "event" => Some(ChannelKind::Event),
        _ => None,
    }
}

fn parse_pin(section: &Section<'_>) -> Option<NumberingPin> {
    let sport = section.string("sport", "");
    let Some(start) = section.get("start").and_then(integer) else {
        warn!("settings.{} has no `start`, skipping the pin", section.name);
        return None;
    };
    if sport.trim().is_empty() {
        warn!("settings.{} has no `sport`, skipping the pin", section.name);
        return None;
    }
    let pin = NumberingPin {
        id: section.i64("id", 0),
        scope: parse_pin_scope(&section.string("scope", "league"), &format!("{}.scope", section.name)),
        sport: sport.trim().to_ascii_lowercase(),
        league_code: section.opt_string("league_code").map(|code| code.trim().to_ascii_lowercase()),
        team_name: section.opt_string("team_name"),
        // A start above the channel ceiling can never be used; a start below
        // one is refused by the validation.
        start: start.min(MAX_CHANNEL),
        end: section.get("end").and_then(integer),
        label: section.opt_string("label"),
        sort_order: section.i64("sort_order", 0),
        enabled: section.bool("enabled", true),
        season_type: section.opt_string("season_type").map(|season| season.trim().to_ascii_lowercase()),
        // The lane resolver compares the stored form, so a segment code and a
        // condition keep the case and spacing they are compared in. A segment
        // list that normalizes to nothing stays raw: it names no segment, and it
        // must not turn into "every segment".
        segments: {
            let raw = section.strings("segments");
            let segments = normalize_segments(&raw);
            if segments.is_empty() {
                raw
            } else {
                segments
            }
        },
        keyword: section.opt_string("keyword").map(|keyword| normalize_keyword(&keyword).unwrap_or(keyword)),
        channel_kind: section.opt_string("channel_kind").and_then(|kind| parse_channel_kind(&kind)),
        channel_group_mode: section.opt_string("channel_group_mode"),
        channel_group_static: section.opt_string("channel_group_static"),
    };
    if let Err(error) = validate_pin(&pin) {
        warn!("settings.{} is not a usable pin ({error}), skipping it", section.name);
        return None;
    }
    Some(pin)
}

fn parse_league_order(section: &Section<'_>, out: &mut BTreeMap<(String, String), i64>) {
    let Some(value) = section.get("league_order") else { return };
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                let Some((sport, league)) = key.split_once('|').or_else(|| key.split_once('/')) else {
                    warn!("settings.{}.league_order.{key} must read `sport|league`, skipping it", section.name);
                    continue;
                };
                match integer(entry) {
                    Some(priority) => {
                        out.insert((sport.trim().to_ascii_lowercase(), league.trim().to_ascii_lowercase()), priority);
                    }
                    None => warn!("settings.{}.league_order.{key} must be an integer, skipping it", section.name),
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let entry = Section::of(item, format!("{}.league_order[{index}]", section.name));
                let sport = entry.string("sport", "");
                let league = entry.string("league", "");
                if sport.trim().is_empty() || league.trim().is_empty() {
                    warn!("settings.{}.league_order[{index}] needs `sport` and `league`, skipping it", section.name);
                    continue;
                }
                out.insert(
                    (sport.trim().to_ascii_lowercase(), league.trim().to_ascii_lowercase()),
                    entry.i64("priority", 0),
                );
            }
        }
        _ => warn!("settings.{}.league_order must be an object or a list, using none", section.name),
    }
}

/// The numbering configuration: range, stability, lanes (pins), priority teams
/// and the daily reset.
#[must_use]
pub fn parse_numbering(value: &Value, base_timezone: &str) -> NumberingSettings {
    let section = Section::of(value, "numbering");
    let base = NumberingSettings::default();
    let range_start = section.i64("range_start", base.range_start).clamp(1, MAX_CHANNEL);
    let range_end = section.get("range_end").and_then(integer).filter(|end| *end > range_start);
    if section.get("range_end").is_some() && range_end.is_none() {
        warn!("settings.numbering.range_end must be above range_start, using an open range");
    }
    let stability = match section.string("stability", "compact").trim().to_ascii_lowercase().as_str() {
        "gap" => StabilityMode::Gap,
        "strict" => StabilityMode::Strict,
        "compact" | "" => StabilityMode::Compact,
        other => {
            warn!("settings.numbering.stability: `{other}` is unknown, using `compact`");
            StabilityMode::Compact
        }
    };
    let order = match section.string("order", "sport_league").trim().to_ascii_lowercase().as_str() {
        "start_time" => ChannelOrderMode::StartTime,
        "sport_league" | "" => ChannelOrderMode::SportLeague,
        other => {
            warn!("settings.numbering.order: `{other}` is unknown, using `sport_league`");
            ChannelOrderMode::SportLeague
        }
    };
    let mut league_order = BTreeMap::new();
    parse_league_order(&section, &mut league_order);
    let timezone = match section.string("timezone", "") {
        configured if configured.trim().is_empty() => base_timezone.to_string(),
        configured => configured,
    };
    NumberingSettings {
        range_start,
        range_end,
        stability,
        gap_size: section.i64("gap_size", base.gap_size).max(1),
        order,
        sport_order: section
            .i64_map("sport_order")
            .into_iter()
            .map(|(sport, priority)| (sport.to_ascii_lowercase(), priority))
            .collect(),
        league_order,
        priority_teams: section
            .objects("priority_teams")
            .iter()
            .filter_map(|entry| {
                let sport = entry.string("sport", "");
                let team_name = entry.string("team_name", "");
                if sport.trim().is_empty() || team_name.trim().is_empty() {
                    warn!("settings.{} needs `sport` and `team_name`, skipping it", entry.name);
                    return None;
                }
                Some(PriorityTeam {
                    sport: sport.trim().to_ascii_lowercase(),
                    team_name: team_name.trim().to_string(),
                    scope: parse_priority_scope(&entry.string("scope", "league"), &format!("{}.scope", entry.name)),
                })
            })
            .collect(),
        pins: section.objects("pins").iter().filter_map(parse_pin).collect(),
        race_feed_keys: section
            .sub("race_feed_keys")
            .map()
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| {
                        let (league, keyword) = key.split_once('|').or_else(|| key.split_once('/'))?;
                        let target = value.as_str()?.trim();
                        if league.trim().is_empty() || keyword.trim().is_empty() || target.is_empty() {
                            return None;
                        }
                        Some(((league.trim().to_ascii_lowercase(), keyword.trim().to_string()), target.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        reset_enabled: section.bool("reset_enabled", true),
        reset_time_minutes: section.u32("reset_time_minutes", base.reset_time_minutes).min(1_439),
        timezone,
    }
}

// =============================================================================
// TEAMS
// =============================================================================

/// The configured team channels, in configuration order.
///
/// An entry without a league or a team is skipped; an unknown `mode` reads as
/// `guide` and an unknown `lifecycle` as `persistent`, each with a warning.
#[must_use]
pub fn parse_teams(value: &Value) -> Vec<TeamSettings> {
    let mut teams: Vec<TeamSettings> = Vec::new();
    for section in object_array(value, "teams") {
        let league = section.string("league", "").trim().to_ascii_lowercase();
        let team = section.string("team", "").trim().to_string();
        if league.is_empty() || team.is_empty() {
            warn!("settings.{} needs `league` and `team`, skipping it", section.name);
            continue;
        }
        let mode_text = section.string("mode", "guide");
        let mode = TeamMode::parse(&mode_text).unwrap_or_else(|| {
            warn!("settings.{}.mode: `{mode_text}` is unknown, using `guide`", section.name);
            TeamMode::Guide
        });
        let lifecycle_text = section.string("lifecycle", "persistent");
        let lifecycle = TeamLifecycle::parse(&lifecycle_text).unwrap_or_else(|| {
            warn!("settings.{}.lifecycle: `{lifecycle_text}` is unknown, using `persistent`", section.name);
            TeamLifecycle::Persistent
        });
        if mode == TeamMode::Guide && section.get("lifecycle").is_some() {
            debug!("settings.{}.lifecycle only applies to a managed team channel", section.name);
        }
        teams.push(TeamSettings {
            league,
            team,
            channel_id: section.opt_string("channel_id").map(|id| id.trim().to_string()).filter(|id| !id.is_empty()),
            mode,
            lifecycle,
            template: section
                .opt_string("template")
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
        });
    }
    teams.truncate(MAX_TEAMS);
    teams
}

// =============================================================================
// TEMPLATES, FILLER, GROUP, FALLBACK
// =============================================================================

/// How rendered dates, times and matchups are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderPreferences {
    pub time_format_24h: bool,
    pub show_timezone: bool,
    pub matchup_order: MatchupOrder,
    pub art_base_url: String,
}

impl Default for RenderPreferences {
    fn default() -> Self {
        Self {
            time_format_24h: false,
            show_timezone: true,
            matchup_order: MatchupOrder::Auto,
            art_base_url: String::new(),
        }
    }
}

impl RenderPreferences {
    /// The resolver settings for one run.
    #[must_use]
    pub fn settings(&self, timezone: Tz, now_unix: i64) -> RenderSettings {
        RenderSettings {
            timezone,
            now_unix,
            time_format_24h: self.time_format_24h,
            show_timezone: self.show_timezone,
            matchup_order: self.matchup_order,
            art_base_url: self.art_base_url.clone(),
        }
    }
}

/// The template catalog, its assignments and the render preferences.
#[derive(Debug, Clone)]
pub struct PluginTemplates {
    /// Built-in starters first, then configured templates by name.
    pub items: Vec<Template>,
    pub assignments: Vec<TemplateAssignment>,
    pub fallback: Option<String>,
    pub render: RenderPreferences,
}

impl PluginTemplates {
    /// The template with `name`, case-insensitively.
    #[must_use]
    pub fn template(&self, name: &str) -> Option<&Template> {
        self.items.iter().find(|template| template.name.eq_ignore_ascii_case(name.trim()))
    }

    /// The event template an event uses when the plan names none: the
    /// configured fallback, else the built-in starter for its sport.
    #[must_use]
    pub fn event_template(&self, sport: &str, league: &str) -> Option<&Template> {
        if let Some(name) = self.fallback.as_deref() {
            if let Some(template) = self.template(name) {
                return Some(template);
            }
        }
        self.template(default_event_starter(sport, league)).or_else(|| {
            self.items.iter().find(|template| template.template_type == crate::templates::model::TemplateType::Event)
        })
    }
}

fn default_event_starter(sport: &str, league: &str) -> &'static str {
    match sport.trim().to_ascii_lowercase().as_str() {
        "soccer" => {
            if crate::templates::naming::is_national_team_league(Some(league)) {
                "International Event (Starter)"
            } else {
                "Soccer Club Event (Starter)"
            }
        }
        "mma" | "boxing" => "Combat Event (Starter)",
        "tennis" => "Tennis Event (Starter)",
        "racing" => "Racing Event (Starter)",
        _ => {
            if league.to_ascii_lowercase().contains("college") {
                "College Event (Starter)"
            } else {
                DEFAULT_EVENT_TEMPLATE
            }
        }
    }
}

/// The template catalog. Configured templates replace a built-in of the same
/// name; the rest of the built-in starter set stays available.
#[must_use]
pub fn parse_templates(value: &Value) -> PluginTemplates {
    let section = Section::of(value, "templates");
    let mut items = Template::defaults().to_vec();
    let mut parsed = Vec::new();
    for entry in section.objects("items") {
        match serde_json::from_value::<Template>(entry.raw().clone()) {
            Ok(template) if !template.name.trim().is_empty() => parsed.push(template),
            Ok(_) => warn!("settings.{} has no `name`, skipping it", entry.name),
            Err(err) => warn!("settings.{} is not a template, skipping it: {err}", entry.name),
        }
    }
    for template in parsed {
        match items.iter_mut().find(|existing| existing.name.eq_ignore_ascii_case(&template.name)) {
            Some(existing) => *existing = template,
            None => items.push(template),
        }
    }
    let mut assignments = Vec::new();
    for entry in section.objects("assignments") {
        let template = entry.string("template", "");
        if template.trim().is_empty() {
            warn!("settings.{} has no `template`, skipping it", entry.name);
            continue;
        }
        assignments.push(TemplateAssignment {
            template: template.trim().to_string(),
            sports: entry.get("sports").map(|_| entry.strings("sports")),
            leagues: entry.get("leagues").map(|_| entry.strings("leagues")),
        });
    }
    let fallback = section
        .opt_string("fallback")
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| Some(DEFAULT_EVENT_TEMPLATE.to_string()));
    let render = RenderPreferences {
        time_format_24h: section.bool("time_format_24h", false),
        show_timezone: section.bool("show_timezone", true),
        matchup_order: MatchupOrder::parse(&section.string("matchup_order", "auto")),
        art_base_url: section.string("art_base_url", "").trim().to_string(),
    };
    PluginTemplates { items, assignments, fallback, render }
}

/// Which filler registers a channel gets and how much of the window they fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillerSettings {
    pub pregame_enabled: bool,
    pub postgame_enabled: bool,
    pub idle_enabled: bool,
    /// Minutes before the event to fill; `0` fills the whole create-to-start gap.
    pub pregame_minutes: i64,
    /// Minutes after the event to fill; `0` fills the whole end-to-delete gap.
    pub postgame_minutes: i64,
}

impl Default for FillerSettings {
    fn default() -> Self {
        Self {
            pregame_enabled: true,
            postgame_enabled: true,
            idle_enabled: true,
            pregame_minutes: 0,
            postgame_minutes: 0,
        }
    }
}

/// The filler configuration.
#[must_use]
pub fn parse_filler(value: &Value) -> FillerSettings {
    let section = Section::of(value, "filler");
    FillerSettings {
        pregame_enabled: section.bool("pregame", true),
        postgame_enabled: section.bool("postgame", true),
        idle_enabled: section.bool("idle", true),
        pregame_minutes: section.i64("pregame_minutes", 0).clamp(0, 20_160),
        postgame_minutes: section.i64("postgame_minutes", 0).clamp(0, 20_160),
    }
}

/// The channel group configuration: one string pattern or mode, matching the
/// string-only `channel_group` in `config-schema.json`. A value of another type
/// reads as the default with a warning.
#[must_use]
pub fn parse_channel_group(value: &Value) -> GroupSettings {
    let mode = match value.as_str() {
        Some(pattern) => pattern.trim().to_string(),
        None => {
            if !value.is_null() {
                warn!("settings.channel_group must be a string, using `{DEFAULT_CHANNEL_GROUP}`");
            }
            DEFAULT_CHANNEL_GROUP.to_string()
        }
    };
    GroupSettings {
        mode: if mode.is_empty() { DEFAULT_CHANNEL_GROUP.to_string() } else { mode },
        static_group: String::new(),
        league_overrides: BTreeMap::new(),
    }
}

/// Which streams of one event become managed channels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FallbackStreams {
    /// Only the best-ranked stream.
    #[default]
    BestOnly,
    /// One channel per stream sharing a failover group key.
    Failover,
}

/// The fallback-stream mode; an unknown value reads as `best_only`.
#[must_use]
pub fn parse_fallback_streams(value: &Value) -> FallbackStreams {
    match value.as_str().map(|text| text.trim().to_ascii_lowercase()) {
        Some(mode) if mode == "failover" => FallbackStreams::Failover,
        Some(mode) if mode.is_empty() || mode == "best_only" => FallbackStreams::BestOnly,
        Some(mode) => {
            warn!("settings.fallback_streams: `{mode}` is unknown, using `best_only`");
            FallbackStreams::BestOnly
        }
        None => {
            if !value.is_null() {
                warn!("settings.fallback_streams must be a string, using `best_only`");
            }
            FallbackStreams::BestOnly
        }
    }
}

/// A boolean switch that is on when absent or unreadable.
#[must_use]
pub fn parse_switch(value: &Value, name: &str) -> bool {
    match value {
        Value::Null => true,
        other => boolean(other).unwrap_or_else(|| {
            warn!("settings.{name} must be a boolean, using `true`");
            true
        }),
    }
}

/// The auto-update switch; a missing value is on.
#[must_use]
pub fn parse_auto_update(value: &Value) -> bool { parse_switch(value, "auto_update") }

/// The logo-cache switch; a missing value is on.
#[must_use]
pub fn parse_cache_logos(value: &Value) -> bool { parse_switch(value, "cache_logos") }

// =============================================================================
// DEFAULTS
// =============================================================================

/// The default of every top-level setting, in the shape `config-schema.json`
/// declares. A test keeps the two in step.
#[must_use]
pub fn defaults_json() -> Value {
    serde_json::json!({
        "leagues": [],
        "days_ahead": DEFAULT_DAYS_AHEAD,
        "timezone": time::DEFAULT_TZ,
        "espn_base_url": DEFAULT_ESPN_BASE_URL,
        "openligadb_base_url": DEFAULT_OPENLIGADB_BASE_URL,
        "jolpica_base_url": DEFAULT_JOLPICA_BASE_URL,
        "thesportsdb_base_url": DEFAULT_THESPORTSDB_BASE_URL,
        "mlbstats_base_url": DEFAULT_MLBSTATS_BASE_URL,
        "hockeytech_base_url": DEFAULT_HOCKEYTECH_BASE_URL,
        "nascar_base_url": DEFAULT_NASCAR_BASE_URL,
        "squiggle_base_url": DEFAULT_SQUIGGLE_BASE_URL,
        "bellmedia_base_url": DEFAULT_BELLMEDIA_BASE_URL,
        "teams": [],
        "team_schedule_days_ahead": DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD,
        "channel_id_format": channel_id::DEFAULT_FORMAT,
        "cache_logos": true,
        "sources": [],
        "lifecycle": {
            "create": "same_day",
            "delete": "same_day",
            "pre_buffer_minutes": 60,
            "post_buffer_minutes": 60,
            "default_duration_hours": 3.0,
            "sport_durations": {},
            "include_final_events": false,
            "create_postponed": true,
            "league_overrides": {},
            "duplicate_mode": "consolidate",
            "keywords": [],
            "race_feed_keywords": {},
            "feed_separation": {
                "enabled": false,
                "sports": [],
                "label_style": "team_name",
                "unlabeled": "separate",
                "home_terms": [],
                "away_terms": []
            },
            "ordering": {
                "rules": [],
                "pin_top_stream_while_live": true
            },
            "untagged_keyword_label": null,
            "timezone": ""
        },
        "numbering": {
            "range_start": 101,
            "range_end": null,
            "stability": "compact",
            "gap_size": 3,
            "order": "sport_league",
            "sport_order": {},
            "league_order": {},
            "priority_teams": [],
            "pins": [],
            "reset_enabled": true,
            "reset_time_minutes": 240,
            "timezone": ""
        },
        "channel_group": DEFAULT_CHANNEL_GROUP,
        "fallback_streams": "best_only",
        "templates": {
            "items": [],
            "assignments": [],
            "fallback": DEFAULT_EVENT_TEMPLATE,
            "time_format_24h": false,
            "show_timezone": true,
            "matchup_order": "auto",
            "art_base_url": ""
        },
        "filler": {
            "pregame": true,
            "postgame": true,
            "idle": true,
            "pregame_minutes": 0,
            "postgame_minutes": 0
        },
        "auto_update": true
    })
}

// =============================================================================
// SETTINGS ACCESSORS
// =============================================================================

/// `text` as a league code: trimmed and lowercased, `None` when it is empty,
/// longer than 41 bytes or holds a character other than ASCII letters, digits,
/// `.`, `_` and `-` (ESPN codes such as `ger.dfb_pokal` carry underscores).
pub(crate) fn league_code(text: &str) -> Option<String> {
    let code = text.trim().to_ascii_lowercase();
    let valid = !code.is_empty()
        && code.len() <= 41
        && code.chars().all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'));
    valid.then_some(code)
}

/// Trims, lowercases, validates and deduplicates league codes, keeping order.
fn normalize_codes(raw: &[String]) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    for code in raw.iter().filter_map(|value| league_code(value)) {
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    if codes.len() > MAX_LEAGUES {
        warn!("settings.leagues: {} league code(s) configured, keeping the first {MAX_LEAGUES}", codes.len());
        codes.truncate(MAX_LEAGUES);
    }
    codes
}

impl Settings {
    /// The leagues to track, in the configured order: trimmed, lowercase, unique,
    /// at most [`MAX_LEAGUES`]. A code the league table does not know is kept —
    /// the run reports it — unless its characters could not be part of a league
    /// code or a cache key.
    #[must_use]
    pub fn league_codes(&self) -> Vec<String> { normalize_codes(&self.leagues) }

    /// Every league the plugin reads: the global list plus every source override,
    /// deduplicated and at most [`MAX_LEAGUES`].
    #[must_use]
    pub fn all_league_codes(&self) -> Vec<String> {
        let mut codes = self.league_codes();
        let mut dropped = 0usize;
        for source in self.sources() {
            for code in source.leagues {
                if codes.contains(&code) {
                    continue;
                }
                if codes.len() == MAX_LEAGUES {
                    dropped += 1;
                    continue;
                }
                codes.push(code);
            }
        }
        if dropped > 0 {
            warn!(
                "settings.sources[].leagues: {dropped} league code(s) beyond the {MAX_LEAGUES} league bound are dropped"
            );
        }
        codes
    }

    /// Days of schedules to keep after today.
    #[must_use]
    pub fn days_ahead(&self) -> u32 { self.days_ahead.clamp(MIN_DAYS_AHEAD, MAX_DAYS_AHEAD) }

    /// The configured team channels.
    #[must_use]
    pub fn teams(&self) -> Vec<TeamSettings> { parse_teams(&self.teams) }

    /// Days of team schedules to keep after today.
    #[must_use]
    pub fn team_schedule_days_ahead(&self) -> u32 {
        self.team_schedule_days_ahead.clamp(MIN_TEAM_SCHEDULE_DAYS_AHEAD, MAX_TEAM_SCHEDULE_DAYS_AHEAD)
    }

    /// The format of a team channel id; an empty value reads as the default.
    #[must_use]
    pub fn channel_id_format(&self) -> &str {
        let format = self.channel_id_format.trim();
        if format.is_empty() {
            channel_id::DEFAULT_FORMAT
        } else {
            format
        }
    }

    /// The configured timezone.
    pub fn timezone(&self) -> Result<Tz, String> { time::resolve_tz(&self.timezone) }

    /// The configured timezone, falling back to UTC. The host starts a fresh guest instance per
    /// call, so the warning is logged once per call and bad value, not for every event.
    #[must_use]
    pub fn timezone_or_utc(&self) -> Tz {
        // The guest runs on one thread; thread-local keeps parallel tests apart.
        thread_local! {
            static WARNED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        }
        self.timezone().unwrap_or_else(|err| {
            let first = WARNED.with_borrow_mut(|warned| {
                let first = warned.as_deref() != Some(self.timezone.as_str());
                if first {
                    *warned = Some(self.timezone.clone());
                }
                first
            });
            if first {
                warn!("settings.timezone: {err}, using UTC");
            }
            Tz::UTC
        })
    }

    /// Trims `raw`, strips trailing slashes, and falls back to `default` when blank.
    fn trimmed_url<'a>(raw: &'a str, default: &'a str) -> &'a str {
        let base = raw.trim().trim_end_matches('/');
        if base.is_empty() {
            default
        } else {
            base
        }
    }

    /// The ESPN base URL without a trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str { Self::trimmed_url(&self.espn_base_url, DEFAULT_ESPN_BASE_URL) }

    /// The OpenLigaDB base URL without a trailing slash.
    #[must_use]
    pub fn openligadb_base_url(&self) -> &str {
        Self::trimmed_url(&self.openligadb_base_url, DEFAULT_OPENLIGADB_BASE_URL)
    }

    /// The Jolpica-F1 base URL without a trailing slash.
    #[must_use]
    pub fn jolpica_base_url(&self) -> &str { Self::trimmed_url(&self.jolpica_base_url, DEFAULT_JOLPICA_BASE_URL) }

    /// The TheSportsDB base URL without a trailing slash.
    #[must_use]
    pub fn thesportsdb_base_url(&self) -> &str {
        Self::trimmed_url(&self.thesportsdb_base_url, DEFAULT_THESPORTSDB_BASE_URL)
    }

    /// The MLB Stats API base URL without a trailing slash.
    #[must_use]
    pub fn mlbstats_base_url(&self) -> &str { Self::trimmed_url(&self.mlbstats_base_url, DEFAULT_MLBSTATS_BASE_URL) }

    /// The HockeyTech feed base URL without a trailing slash.
    #[must_use]
    pub fn hockeytech_base_url(&self) -> &str {
        Self::trimmed_url(&self.hockeytech_base_url, DEFAULT_HOCKEYTECH_BASE_URL)
    }

    /// The NASCAR schedule feed base URL without a trailing slash.
    #[must_use]
    pub fn nascar_base_url(&self) -> &str { Self::trimmed_url(&self.nascar_base_url, DEFAULT_NASCAR_BASE_URL) }

    /// The Squiggle API base URL without a trailing slash.
    #[must_use]
    pub fn squiggle_base_url(&self) -> &str { Self::trimmed_url(&self.squiggle_base_url, DEFAULT_SQUIGGLE_BASE_URL) }

    /// The Bell Media API base URL without a trailing slash.
    #[must_use]
    pub fn bellmedia_base_url(&self) -> &str { Self::trimmed_url(&self.bellmedia_base_url, DEFAULT_BELLMEDIA_BASE_URL) }

    /// The TheSportsDB API key, trimmed and falling back to
    /// [`DEFAULT_THESPORTSDB_API_KEY`] when blank.
    #[must_use]
    pub fn thesportsdb_api_key(&self) -> &str {
        let trimmed = self.thesportsdb_api_key.trim();
        if trimmed.is_empty() {
            DEFAULT_THESPORTSDB_API_KEY
        } else {
            trimmed
        }
    }

    /// The configured sources.
    #[must_use]
    pub fn sources(&self) -> Vec<SourceSettings> { parse_sources(&self.sources) }

    /// The source configured for `input`, compared by trimmed name.
    #[must_use]
    pub fn source_for(&self, input: &str) -> Option<SourceSettings> {
        let input = input.trim();
        self.sources().into_iter().find(|source| source.input.eq_ignore_ascii_case(input))
    }

    /// The channel group configuration.
    #[must_use]
    pub fn channel_group(&self) -> GroupSettings { parse_channel_group(&self.channel_group) }

    /// The numbering configuration.
    #[must_use]
    pub fn numbering(&self) -> NumberingSettings { parse_numbering(&self.numbering, self.timezone_or_utc().name()) }

    /// The template catalog and render preferences.
    #[must_use]
    pub fn templates(&self) -> PluginTemplates { parse_templates(&self.templates) }

    /// Whether logo URLs are fetched through the host image cache.
    #[must_use]
    pub fn cache_logos(&self) -> bool { parse_cache_logos(&self.cache_logos) }

    /// The filler configuration.
    #[must_use]
    pub fn filler(&self) -> FillerSettings { parse_filler(&self.filler) }

    /// The fallback-stream mode.
    #[must_use]
    pub fn fallback_streams(&self) -> FallbackStreams { parse_fallback_streams(&self.fallback_streams) }

    /// Whether a changed lifecycle window asks the host for a playlist update.
    #[must_use]
    pub fn auto_update(&self) -> bool { parse_auto_update(&self.auto_update) }

    /// The full lifecycle configuration, with the numbering, group and template
    /// sections folded in.
    #[must_use]
    pub fn lifecycle(&self) -> LifecycleSettings {
        let timezone = self.timezone_or_utc().name().to_string();
        parse_lifecycle(&self.lifecycle, &timezone, self.channel_group(), self.numbering(), &self.templates())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::{mock, prelude::PluginSettings};

    fn parse(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

    /// Every value a schema field offers in `x-options` passes the field's own
    /// `pattern`, so the settings form never rejects an offered choice.
    #[test]
    fn offered_options_match_their_pattern() {
        fn walk(node: &Value, path: &str, checked: &mut usize) {
            match node {
                Value::Object(map) => {
                    if let Some(options) = map.get("x-options").and_then(Value::as_array) {
                        let pattern = map
                            .get("pattern")
                            .or_else(|| map.get("items").and_then(|items| items.get("pattern")))
                            .and_then(Value::as_str);
                        if let Some(pattern) = pattern {
                            let regex = fancy_regex::Regex::new(pattern).expect("the schema pattern compiles");
                            for option in options {
                                let value = option["value"].as_str().expect("an option value is a string");
                                assert!(
                                    regex.is_match(value).expect("the pattern runs"),
                                    "`{path}` offers `{value}`, which fails `{pattern}`"
                                );
                                *checked += 1;
                            }
                        }
                    }
                    for (key, child) in map {
                        walk(child, &format!("{path}/{key}"), checked);
                    }
                }
                Value::Array(items) => items.iter().for_each(|child| walk(child, path, checked)),
                _ => {}
            }
        }
        let schema: Value = serde_json::from_str(include_str!("../config-schema.json")).expect("the schema is json");
        let mut checked = 0;
        walk(&schema, "", &mut checked);
        assert!(checked > 0, "the schema offers patterned options");
    }

    #[test]
    fn the_defaults_match_the_schema() {
        let schema: Value = serde_json::from_str(include_str!("../config-schema.json")).expect("the schema is json");
        let properties = schema["properties"].as_object().expect("the schema has properties");
        let defaults = defaults_json();
        let is_secret = |property: &Value| {
            property.get("writeOnly").and_then(Value::as_bool) == Some(true)
                || property.get("format").and_then(Value::as_str) == Some("password")
        };
        let non_secret_count = properties.values().filter(|property| !is_secret(property)).count();
        assert_eq!(
            non_secret_count,
            defaults.as_object().expect("defaults are an object").len(),
            "every non-secret property has a default"
        );
        for (key, property) in properties {
            if is_secret(property) {
                assert!(property.get("default").is_none(), "secret property `{key}` must not carry a schema default");
            } else {
                assert_eq!(property.get("default"), defaults.get(key), "schema default of `{key}`");
            }
        }
        assert!(is_secret(&properties["thesportsdb_api_key"]));
        // The Rust side of the nested sections matches the same document.
        let settings = parse("{}");
        let lifecycle = settings.lifecycle();
        assert_eq!(lifecycle.timing.pre_buffer_minutes, 60);
        assert_eq!(lifecycle.timing.post_buffer_minutes, 60);
        assert_eq!(lifecycle.timing.default_duration_hours, 3.0);
        assert_eq!(lifecycle.timing.timezone, time::DEFAULT_TZ);
        assert_eq!(lifecycle.numbering.range_start, 101);
        assert_eq!(lifecycle.numbering.gap_size, 3);
        assert_eq!(lifecycle.numbering.reset_time_minutes, 240);
        assert_eq!(settings.filler().pregame_minutes, 0);
        assert_eq!(settings.templates().fallback.as_deref(), Some(DEFAULT_EVENT_TEMPLATE));
        assert_eq!(settings.fallback_streams(), FallbackStreams::BestOnly);
        assert!(settings.cache_logos());
    }

    #[test]
    fn the_starter_set_seeds_the_catalog() {
        let settings = parse("{}");
        let templates = settings.templates();
        assert_eq!(templates.items.len(), Template::defaults().len());
        let team = templates.template("Default Team (Starter)").expect("starter");
        assert_eq!(team.idle_content.title, "No {team_name} Game Today");
        assert_eq!(templates.fallback.as_deref(), Some(DEFAULT_EVENT_TEMPLATE));
        assert_eq!(settings.lifecycle().templates.len(), Template::defaults().len());

        // A configured template replaces the starter of the same name.
        let custom = parse(
            r#"{"templates":{"items":[{"name":"Default Event (Starter)","template_type":"event","title_format":"EIGEN {league}"}]}}"#,
        );
        let custom = custom.templates();
        let overridden = custom.template("Default Event (Starter)").expect("override");
        assert_eq!(overridden.title_format, "EIGEN {league}");
        assert!(custom.template("Default Team (Starter)").is_some(), "the rest of the starter set stays");
    }

    #[test]
    fn the_logo_switch_reads_leniently() {
        assert!(parse("{}").cache_logos());
        assert!(!parse(r#"{"cache_logos":false}"#).cache_logos());
        assert!(!parse(r#"{"cache_logos":"off"}"#).cache_logos());
        assert!(parse(r#"{"cache_logos":[1]}"#).cache_logos());
    }

    #[test]
    fn an_empty_configuration_reads_every_default() {
        let settings = parse("{}");
        assert!(settings.league_codes().is_empty(), "nothing is tracked until a league is configured");
        assert_eq!(settings.days_ahead(), 3);
        assert_eq!(settings.timezone().expect("UTC resolves"), Tz::UTC);
        assert_eq!(settings.base_url(), DEFAULT_ESPN_BASE_URL);
        assert_eq!(settings.openligadb_base_url(), DEFAULT_OPENLIGADB_BASE_URL);
        assert_eq!(settings.jolpica_base_url(), DEFAULT_JOLPICA_BASE_URL);
        assert_eq!(settings.thesportsdb_base_url(), DEFAULT_THESPORTSDB_BASE_URL);
        assert_eq!(settings.thesportsdb_api_key(), DEFAULT_THESPORTSDB_API_KEY);
        assert_eq!(settings.mlbstats_base_url(), DEFAULT_MLBSTATS_BASE_URL);
        assert_eq!(settings.hockeytech_base_url(), DEFAULT_HOCKEYTECH_BASE_URL);
        assert_eq!(settings.nascar_base_url(), DEFAULT_NASCAR_BASE_URL);
        assert_eq!(settings.squiggle_base_url(), DEFAULT_SQUIGGLE_BASE_URL);
        assert_eq!(settings.bellmedia_base_url(), DEFAULT_BELLMEDIA_BASE_URL);
        assert!(settings.sources().is_empty());
        assert_eq!(settings.channel_group().mode, DEFAULT_CHANNEL_GROUP);
        assert_eq!(settings.fallback_streams(), FallbackStreams::BestOnly);
        assert!(settings.auto_update());
        assert_eq!(settings.filler(), FillerSettings::default());
        assert_eq!(settings.numbering().range_start, 101);
        assert_eq!(settings.numbering().stability, StabilityMode::Compact);
        assert_eq!(settings.numbering().timezone, "UTC");
        let lifecycle = settings.lifecycle();
        assert_eq!(lifecycle.timing.timezone, "UTC");
        assert_eq!(lifecycle.duplicate_mode, DuplicateMode::Consolidate);
        assert_eq!(lifecycle.template_fallback.as_deref(), Some(DEFAULT_EVENT_TEMPLATE));
        assert_eq!(lifecycle.templates.len(), Template::defaults().len());
        assert!(lifecycle.ordering.pin_top_stream_while_live);
        assert_eq!(lifecycle.group.mode, DEFAULT_CHANNEL_GROUP);
    }

    #[test]
    fn league_codes_are_normalized_deduplicated_and_bounded() {
        let settings = parse(
            r#"{"leagues":[" NFL ","nfl","eng.1","bad code","","nba","eng.1","uefa.champions","Ger.DFB_Pokal"]}"#,
        );
        assert_eq!(settings.league_codes(), ["nfl", "eng.1", "nba", "uefa.champions", "ger.dfb_pokal"]);

        mock::reset();
        let many: Vec<String> = (0..50).map(|index| format!("\"l{index}\"")).collect();
        let capped = parse(&format!(r#"{{"leagues":[{}]}}"#, many.join(",")));
        assert_eq!(capped.league_codes().len(), MAX_LEAGUES);
        assert_eq!(capped.league_codes()[0], "l0");
        assert_eq!(capped.league_codes()[MAX_LEAGUES - 1], format!("l{}", MAX_LEAGUES - 1));
        assert!(
            mock::logs().iter().any(|line| line.message.contains("50 league code(s) configured")),
            "a cut is logged: {:?}",
            mock::logs()
        );
    }

    #[test]
    fn all_league_codes_unions_the_global_list_and_the_source_overrides() {
        let settings = parse(
            r#"{
                "leagues": ["nfl", "nba"],
                "sources": [
                    { "input": "Provider A", "leagues": ["NFL", "eng.1"] },
                    { "input": "Provider B", "leagues": ["mlb", "nba"] }
                ]
            }"#,
        );
        assert_eq!(settings.all_league_codes(), ["nfl", "nba", "eng.1", "mlb"]);
    }

    #[test]
    fn all_league_codes_stay_bounded_and_log_the_cut() {
        mock::reset();
        let global: Vec<String> = (0..MAX_LEAGUES).map(|index| format!("\"g{index}\"")).collect();
        let settings = parse(&format!(
            r#"{{"leagues":[{}],"sources":[{{"input":"Provider A","leagues":["extra.1","extra.2"]}}]}}"#,
            global.join(",")
        ));
        assert_eq!(settings.all_league_codes().len(), MAX_LEAGUES);
        assert!(
            mock::logs().iter().any(|line| line.message.contains("league bound")),
            "the cut is logged: {:?}",
            mock::logs()
        );
    }

    #[test]
    fn teams_parse_league_team_mode_lifecycle_and_template() {
        let settings = parse(
            r#"{
                "teams": [
                    {"league":"NFL","team":" Detroit Lions "},
                    {"league":"eng.1","team":"Liverpool","channel_id":" lfc-hd ","mode":"managed","lifecycle":"in_season","template":"Soccer Team (Starter)"},
                    {"league":"nba","team":"Lakers","mode":"tv","lifecycle":"weekly"},
                    {"league":"nfl","team":""},
                    "junk"
                ],
                "team_schedule_days_ahead": 0,
                "channel_id_format": " {team_abbrev}-{league_id} "
            }"#,
        );
        let teams = settings.teams();
        assert_eq!(teams.len(), 3, "the entry without a team and the non-object are skipped");
        assert_eq!(teams[0].league, "nfl");
        assert_eq!(teams[0].team, "Detroit Lions");
        assert_eq!(teams[0].mode, TeamMode::Guide);
        assert_eq!(teams[0].lifecycle, TeamLifecycle::Persistent);
        assert_eq!(teams[0].channel_id, None);
        assert_eq!(teams[0].template, None);
        assert_eq!(teams[1].channel_id.as_deref(), Some("lfc-hd"));
        assert_eq!(teams[1].mode, TeamMode::Managed);
        assert_eq!(teams[1].lifecycle, TeamLifecycle::InSeason);
        assert_eq!(teams[1].template.as_deref(), Some("Soccer Team (Starter)"));
        assert_eq!(teams[2].mode, TeamMode::Guide, "an unknown mode reads as guide");
        assert_eq!(teams[2].lifecycle, TeamLifecycle::Persistent, "an unknown lifecycle reads as persistent");
        assert_eq!(settings.team_schedule_days_ahead(), MIN_TEAM_SCHEDULE_DAYS_AHEAD);
        assert_eq!(settings.channel_id_format(), "{team_abbrev}-{league_id}");

        assert_eq!(parse("{}").channel_id_format(), channel_id::DEFAULT_FORMAT);
        assert_eq!(parse(r#"{"channel_id_format":"  "}"#).channel_id_format(), channel_id::DEFAULT_FORMAT);
        let wide = parse(r#"{"team_schedule_days_ahead":5000}"#);
        assert_eq!(wide.team_schedule_days_ahead(), MAX_TEAM_SCHEDULE_DAYS_AHEAD);

        let many: Vec<String> = (0..250).map(|index| format!(r#"{{"league":"nfl","team":"t{index}"}}"#)).collect();
        let capped = parse(&format!(r#"{{"teams":[{}]}}"#, many.join(",")));
        assert_eq!(capped.teams().len(), MAX_TEAMS);
    }

    #[test]
    fn the_lookahead_is_clamped_to_the_schema_range() {
        assert_eq!(parse(r#"{"days_ahead":0}"#).days_ahead(), MIN_DAYS_AHEAD);
        assert_eq!(parse(r#"{"days_ahead":1}"#).days_ahead(), 1);
        assert_eq!(parse(r#"{"days_ahead":14}"#).days_ahead(), 14);
        assert_eq!(parse(r#"{"days_ahead":99}"#).days_ahead(), MAX_DAYS_AHEAD);
    }

    #[test]
    fn every_numeric_setting_falls_back_to_its_own_default() {
        assert_eq!(parse("{}").team_schedule_days_ahead(), DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD);
        for json in [r#"{"team_schedule_days_ahead":null}"#, r#"{"team_schedule_days_ahead":"nope"}"#] {
            assert_eq!(
                parse(json).team_schedule_days_ahead(),
                DEFAULT_TEAM_SCHEDULE_DAYS_AHEAD,
                "the team schedule lookahead reads 30 days, not the 3 days of the other field: {json}"
            );
        }
        for json in [r#"{"days_ahead":null}"#, r#"{"days_ahead":"nope"}"#] {
            assert_eq!(parse(json).days_ahead(), DEFAULT_DAYS_AHEAD, "{json}");
        }
    }

    #[test]
    fn the_timezone_and_the_base_url_are_read_leniently() {
        assert_eq!(
            parse(r#"{"timezone":"Europe/Berlin"}"#).timezone().expect("Berlin resolves"),
            "Europe/Berlin".parse::<Tz>().expect("Berlin resolves")
        );
        assert_eq!(parse(r#"{"timezone":""}"#).timezone().expect("empty is UTC"), Tz::UTC);
        assert!(parse(r#"{"timezone":"Mars/Olympus"}"#).timezone().is_err());
        assert_eq!(parse(r#"{"timezone":"Mars/Olympus"}"#).timezone_or_utc(), Tz::UTC);

        assert_eq!(parse(r#"{"espn_base_url":" http://127.0.0.1:1/ "}"#).base_url(), "http://127.0.0.1:1");
        assert_eq!(parse(r#"{"espn_base_url":"  "}"#).base_url(), DEFAULT_ESPN_BASE_URL);
        assert_eq!(
            parse(r#"{"openligadb_base_url":" http://127.0.0.1:2/ "}"#).openligadb_base_url(),
            "http://127.0.0.1:2"
        );
        assert_eq!(parse(r#"{"openligadb_base_url":"  "}"#).openligadb_base_url(), DEFAULT_OPENLIGADB_BASE_URL);
        assert_eq!(parse(r#"{"jolpica_base_url":" http://127.0.0.1:3/ "}"#).jolpica_base_url(), "http://127.0.0.1:3");
        assert_eq!(parse(r#"{"jolpica_base_url":"  "}"#).jolpica_base_url(), DEFAULT_JOLPICA_BASE_URL);
        assert_eq!(
            parse(r#"{"thesportsdb_base_url":" http://127.0.0.1:4/ "}"#).thesportsdb_base_url(),
            "http://127.0.0.1:4"
        );
        assert_eq!(parse(r#"{"thesportsdb_base_url":"  "}"#).thesportsdb_base_url(), DEFAULT_THESPORTSDB_BASE_URL);
        assert_eq!(parse(r#"{"thesportsdb_base_url":"///"}"#).thesportsdb_base_url(), DEFAULT_THESPORTSDB_BASE_URL);
        assert_eq!(parse(r#"{"thesportsdb_api_key":" premium-key-99 "}"#).thesportsdb_api_key(), "premium-key-99");
        assert_eq!(parse(r#"{"thesportsdb_api_key":"   "}"#).thesportsdb_api_key(), DEFAULT_THESPORTSDB_API_KEY);
        assert_eq!(parse(r#"{"thesportsdb_api_key":""}"#).thesportsdb_api_key(), DEFAULT_THESPORTSDB_API_KEY);
        assert_eq!(parse(r#"{"thesportsdb_api_key":null}"#).thesportsdb_api_key(), DEFAULT_THESPORTSDB_API_KEY);
    }

    #[test]
    fn sources_parse_groups_regexes_and_per_source_leagues() {
        let settings = parse(
            r#"{
                "sources": [
                    {
                        "input": "Provider A",
                        "groups": ["^Sports", "("],
                        "include": ["NFL"],
                        "exclude": ["(?i)replay"],
                        "leagues": ["NFL", "nfl", "eng.1"],
                        "teams": "(?<team1>[A-Z]+) vs (?<team2>[A-Z]+)"
                    },
                    { "groups": ["x"] },
                    "junk"
                ]
            }"#,
        );
        let sources = settings.sources();
        assert_eq!(sources.len(), 1, "the source without an input and the non-object are skipped");
        let source = &sources[0];
        assert_eq!(source.input, "Provider A");
        assert_eq!(source.groups.patterns(), ["^Sports"], "the invalid pattern is dropped");
        assert!(source.allows_group("Sports 1"));
        assert!(!source.allows_group("News"));
        assert!(source.allows_name("NFL: Chiefs at Lions"));
        assert!(!source.allows_name("NFL replay"));
        assert_eq!(source.leagues, ["nfl", "eng.1"]);
        assert!(source.custom_regex.teams_enabled());
        assert_eq!(settings.all_league_codes(), ["nfl", "eng.1"]);
    }

    #[test]
    fn feed_team_regex_parses_from_flat_key_and_nested_object() {
        let flat = parse(r#"{"sources":[{"input":"Provider A","feed_team":"(?P<feed_team>[A-Za-z]+) In-Arena"}]}"#);
        let source = &flat.sources()[0];
        assert!(source.custom_regex.feed_team_enabled());
        assert_eq!(source.custom_regex.feed_team_source(), Some("(?P<feed_team>[A-Za-z]+) In-Arena"));

        let nested =
            parse(r#"{"sources":[{"input":"Provider A","custom_regex":{"feed_team":"(?<feed_team>[A-Z]+)"}}]}"#);
        let source = &nested.sources()[0];
        assert!(source.custom_regex.feed_team_enabled());
        assert_eq!(source.custom_regex.feed_team_source(), Some("(?<feed_team>[A-Z]+)"));
    }

    #[test]
    fn an_empty_group_list_scans_every_group() {
        let settings = parse(r#"{"sources":[{"input":"A"}]}"#);
        let source = settings.source_for(" a ").expect("the source matches case-insensitively");
        assert!(source.allows_group("anything"));
    }

    #[test]
    fn lifecycle_section_parses_timing_keywords_and_ordering() {
        let settings = parse(
            r#"{
                "lifecycle": {
                    "create": "before_event",
                    "delete": "after_event",
                    "pre_buffer_minutes": 30,
                    "post_buffer_minutes": 45,
                    "include_final_events": true,
                    "create_postponed": false,
                    "league_overrides": {"ENG.1": {"create": "same_day", "pre_buffer_minutes": 5}},
                    "consolidation_mode": "separate",
                    "keywords": [
                        {"label": "4K", "terms": ["4K"], "behavior": "separate", "sort_order": 2},
                        {"terms": ["ignored"]},
                        "junk"
                    ],
                    "feed_separation": {"enabled": true, "sports": ["Hockey"], "label_style": "home_away", "unlabeled": "ignore", "home_terms": [" HomeOf ", ""], "away_terms": "AwayOf"},
                    "ordering": {"pin_top_stream_while_live": false, "rules": [{"type": "regex", "value": "4K", "priority": 1, "mode": "priority"}]},
                    "untagged_keyword_label": "Other"
                }
            }"#,
        );
        let lifecycle = settings.lifecycle();
        assert_eq!(lifecycle.timing.create, CreateTiming::BeforeEvent);
        assert_eq!(lifecycle.timing.delete, DeleteTiming::AfterEvent);
        assert_eq!(lifecycle.timing.pre_buffer_minutes, 30);
        assert_eq!(lifecycle.timing.post_buffer_minutes, 45);
        assert!(lifecycle.timing.include_final_events);
        assert!(!lifecycle.timing.create_postponed);
        let override_ = lifecycle.timing.league_create_overrides.get("eng.1").expect("the override is lowercased");
        assert_eq!(override_.timing, CreateTiming::SameDay);
        assert_eq!(override_.buffer_minutes, Some(5));
        assert_eq!(lifecycle.duplicate_mode, DuplicateMode::Separate);
        assert_eq!(lifecycle.keywords.len(), 1, "the keyword without a label is skipped");
        assert_eq!(lifecycle.keywords[0].label, "4K");
        assert_eq!(lifecycle.keywords[0].behavior, DuplicateMode::Separate);
        assert_eq!(lifecycle.keywords[0].sort_order, 2);
        assert!(lifecycle.feed_separation.enabled);
        assert_eq!(lifecycle.feed_separation.sports, ["hockey"]);
        assert_eq!(lifecycle.feed_separation.label_style, FeedLabelStyle::HomeAway);
        assert_eq!(lifecycle.feed_separation.unlabeled, UnlabeledStreams::Ignore);
        assert_eq!(lifecycle.feed_separation.home_terms, ["HomeOf"], "terms are trimmed and empty ones dropped");
        assert_eq!(lifecycle.feed_separation.away_terms, ["AwayOf"], "a single string reads as one term");
        assert!(!lifecycle.ordering.pin_top_stream_while_live);
        assert_eq!(lifecycle.ordering.rules.len(), 1);
        assert_eq!(lifecycle.untagged_keyword_label.as_deref(), Some("Other"));
    }

    #[test]
    fn numbering_section_parses_range_pins_and_priorities() {
        let settings = parse(
            r#"{
                "numbering": {
                    "range_start": 500,
                    "range_end": 900,
                    "stability": "gap",
                    "gap_size": 5,
                    "order": "start_time",
                    "sport_order": {"Football": 1},
                    "league_order": {"football|nfl": 2, "nba": 3},
                    "priority_teams": [{"sport": "Football", "team_name": "Kansas City Chiefs", "scope": "all"}, {"sport": ""}],
                    "pins": [
                        {"scope": "team", "sport": "football", "team_name": "Kansas City Chiefs", "start": 1001},
                        {"sport": "nba", "league_code": "nba", "start": 700, "label": "NBA", "scope": "league"},
                        {"scope": "league"}
                    ],
                    "reset_enabled": false,
                    "reset_time_minutes": 300
                }
            }"#,
        );
        let numbering = settings.numbering();
        assert_eq!(numbering.range_start, 500);
        assert_eq!(numbering.range_end, Some(900));
        assert_eq!(numbering.stability, StabilityMode::Gap);
        assert_eq!(numbering.gap_size, 5);
        assert_eq!(numbering.order, ChannelOrderMode::StartTime);
        assert_eq!(numbering.sport_order.get("football"), Some(&1));
        assert_eq!(numbering.league_order.get(&("football".to_string(), "nfl".to_string())), Some(&2));
        assert_eq!(numbering.priority_teams.len(), 1);
        assert_eq!(numbering.priority_teams[0].scope, PriorityScope::All);
        assert_eq!(numbering.pins.len(), 2, "the pin without a start is skipped");
        assert_eq!(numbering.pins[0].scope, PinScope::Team);
        assert_eq!(numbering.pins[1].label.as_deref(), Some("NBA"));
        assert!(!numbering.reset_enabled);
        assert_eq!(numbering.reset_time_minutes, 300);
    }

    #[test]
    fn pins_are_validated_and_clamped_before_they_are_stored() {
        let settings = parse(
            r#"{
                "numbering": {
                    "pins": [
                        {"scope": "team", "sport": "football", "team_name": "Kansas City Chiefs", "start": 0},
                        {"scope": "league", "sport": "nba", "start": 700},
                        {"scope": "sport", "sport": "soccer", "start": 2000000},
                        {"scope": "league", "sport": "nba", "league_code": "nba", "start": 900, "end": 800},
                        {"scope": "league", "sport": "nba", "league_code": "nba", "start": 1700, "label": "NBA"}
                    ]
                }
            }"#,
        );
        let numbering = settings.numbering();
        assert_eq!(numbering.pins.len(), 2, "an invalid pin is skipped: {:?}", numbering.pins);
        assert_eq!(numbering.pins[0].start, MAX_CHANNEL, "an oversized start is clamped");
        assert_eq!(numbering.pins[1].label.as_deref(), Some("NBA"));
        assert_eq!(numbering.pins[1].start, 1700);
    }

    #[test]
    fn a_pin_stores_its_segment_and_keyword_conditions_normalized() {
        let settings = parse(
            r#"{
                "numbering": {
                    "pins": [
                        {"scope": "league", "sport": "racing", "league_code": "f1", "start": 500,
                         "segments": [" Race, Qualifying ", "race"], "keyword": " FEED:Driver:Charles-Leclerc "},
                        {"scope": "league", "sport": "racing", "league_code": "f1", "start": 600,
                         "segments": ["  "]},
                        {"scope": "league", "sport": "racing", "league_code": "f1", "start": 700,
                         "keyword": "   "}
                    ]
                }
            }"#,
        );
        let numbering = settings.numbering();
        assert_eq!(numbering.pins.len(), 2, "a blank keyword still refuses its pin: {:?}", numbering.pins);
        assert_eq!(numbering.pins[0].segments, ["race", "qualifying"], "the codes are stored as they are compared");
        assert_eq!(numbering.pins[0].keyword.as_deref(), Some("feed:driver:charles-leclerc"));
        assert_eq!(
            numbering.pins[1].segments,
            ["  "],
            "a segment list that names no segment does not turn into every segment"
        );
    }

    #[test]
    fn templates_merge_configured_rows_over_the_starters() {
        let settings = parse(
            r#"{
                "templates": {
                    "items": [
                        {"name": "Default Event (Starter)", "template_type": "event", "event_channel_name": "{league}: {team1}"},
                        {"name": "Custom", "template_type": "event", "event_channel_name": "{team1} v {team2}"}
                    ],
                    "assignments": [{"template": "Custom", "sports": ["football"]}, {"sports": []}],
                    "fallback": "Custom"
                }
            }"#,
        );
        let templates = settings.templates();
        assert_eq!(
            templates.template("Default Event (Starter)").expect("replaced").event_channel_name.as_deref(),
            Some("{league}: {team1}")
        );
        assert!(templates.template("Custom").is_some());
        assert!(templates.template("Tennis Event (Starter)").is_some(), "other starters stay available");
        assert_eq!(templates.assignments.len(), 1);
        assert_eq!(templates.assignments[0].template, "Custom");
        assert_eq!(templates.fallback.as_deref(), Some("Custom"));
        assert_eq!(settings.lifecycle().template_fallback.as_deref(), Some("Custom"));
    }

    #[test]
    fn a_bad_timezone_is_logged_once_per_value() {
        mock::reset();
        let bad = parse(r#"{"timezone":"Mars/Olympus"}"#);
        for _ in 0..3 {
            assert_eq!(bad.timezone_or_utc(), Tz::UTC);
        }
        let other = parse(r#"{"timezone":"Venus/Maxwell"}"#);
        assert_eq!(other.timezone_or_utc(), Tz::UTC);
        let count = |name: &str| mock::logs().iter().filter(|line| line.message.contains(name)).count();
        assert_eq!(count("Mars/Olympus"), 1);
        assert_eq!(count("Venus/Maxwell"), 1);
        assert_eq!(parse(r#"{"timezone":"UTC+1"}"#).timezone_or_utc().name(), "Etc/GMT-1");
    }

    #[test]
    fn group_fallback_and_auto_update_parse_leniently() {
        assert_eq!(parse(r#"{"channel_group":"League {league}"}"#).channel_group().mode, "League {league}");
        assert_eq!(parse(r#"{"channel_group":"  "}"#).channel_group().mode, DEFAULT_CHANNEL_GROUP);

        mock::reset();
        let object = parse(r#"{"channel_group":{"mode":"{sport}","static":"Sports"}}"#);
        assert_eq!(object.channel_group().mode, DEFAULT_CHANNEL_GROUP, "the schema is string-only");
        assert!(object.channel_group().static_group.is_empty());
        assert!(mock::logs().iter().any(|line| line.message.contains("channel_group must be a string")));
        assert_eq!(parse(r#"{"channel_group":5}"#).channel_group().mode, DEFAULT_CHANNEL_GROUP);
        assert_eq!(parse(r#"{"fallback_streams":"failover"}"#).fallback_streams(), FallbackStreams::Failover);
        assert_eq!(parse(r#"{"fallback_streams":"nonsense"}"#).fallback_streams(), FallbackStreams::BestOnly);
        assert_eq!(parse(r#"{"fallback_streams":5}"#).fallback_streams(), FallbackStreams::BestOnly);
        assert!(!parse(r#"{"auto_update":false}"#).auto_update());
        assert!(!parse(r#"{"auto_update":"off"}"#).auto_update());
        assert!(parse(r#"{"auto_update":[1]}"#).auto_update());
    }

    #[test]
    fn a_mistyped_top_level_value_reads_its_default_instead_of_failing() {
        mock::reset();
        let settings = parse(
            r#"{"leagues":5,"days_ahead":"many","timezone":5,"espn_base_url":[1],"openligadb_base_url":[1],"jolpica_base_url":[1],"thesportsdb_base_url":[1],"thesportsdb_api_key":987654321,"mlbstats_base_url":[1],"hockeytech_base_url":[1],"nascar_base_url":[1],"squiggle_base_url":[1],"bellmedia_base_url":[1]}"#,
        );
        assert!(settings.league_codes().is_empty());
        assert_eq!(settings.days_ahead(), DEFAULT_DAYS_AHEAD);
        assert_eq!(settings.timezone_or_utc(), Tz::UTC);
        assert_eq!(settings.base_url(), DEFAULT_ESPN_BASE_URL);
        assert_eq!(settings.openligadb_base_url(), DEFAULT_OPENLIGADB_BASE_URL);
        assert_eq!(settings.jolpica_base_url(), DEFAULT_JOLPICA_BASE_URL);
        assert_eq!(settings.thesportsdb_base_url(), DEFAULT_THESPORTSDB_BASE_URL);
        assert_eq!(settings.thesportsdb_api_key(), DEFAULT_THESPORTSDB_API_KEY);
        assert_eq!(settings.mlbstats_base_url(), DEFAULT_MLBSTATS_BASE_URL);
        assert_eq!(settings.hockeytech_base_url(), DEFAULT_HOCKEYTECH_BASE_URL);
        assert_eq!(settings.nascar_base_url(), DEFAULT_NASCAR_BASE_URL);
        assert_eq!(settings.squiggle_base_url(), DEFAULT_SQUIGGLE_BASE_URL);
        assert_eq!(settings.bellmedia_base_url(), DEFAULT_BELLMEDIA_BASE_URL);
        assert!(
            mock::logs().iter().all(|entry| !entry.message.contains("987654321")),
            "a mistyped secret setting never logs its raw value"
        );
        // A single string is a one-element league list.
        assert_eq!(parse(r#"{"leagues":"nfl"}"#).league_codes(), ["nfl"], "a bare string is a one-element list");
        assert_eq!(parse(r#"{"leagues":5}"#).league_codes(), Vec::<String>::new(), "a number is not a list");
        assert_eq!(parse(r#"{"days_ahead":"7"}"#).days_ahead(), 7, "a numeric string parses");
    }

    #[test]
    fn a_mistyped_section_falls_back_to_defaults_without_panicking() {
        let settings = parse(
            r#"{"sources": 5, "lifecycle": "nope", "numbering": [], "templates": 9, "filler": true, "channel_group": 3}"#,
        );
        assert!(settings.sources().is_empty());
        assert_eq!(settings.lifecycle().timing.pre_buffer_minutes, 60);
        assert_eq!(settings.numbering().range_start, 101);
        assert_eq!(settings.templates().fallback.as_deref(), Some(DEFAULT_EVENT_TEMPLATE));
        assert_eq!(settings.filler(), FillerSettings::default());
        assert_eq!(settings.channel_group().mode, DEFAULT_CHANNEL_GROUP);
    }
}
