//! Settings of a generated EPG source: a guide built from the channel names.

use crate::{
    defaults::{
        default_generated_epg_days_future, default_generated_epg_days_past, default_generated_epg_duration_minutes,
        default_generated_epg_event_block_hours, default_generated_epg_max_channels, default_generated_epg_time_format,
        default_ics_dummy_block_hours, default_ics_dummy_min_gap_minutes, default_ics_dummy_title,
        default_ics_timezone, is_default_generated_epg_days_future, is_default_generated_epg_days_past,
        is_default_generated_epg_duration_minutes, is_default_generated_epg_event_block_hours,
        is_default_generated_epg_max_channels, is_default_generated_epg_time_format, is_default_ics_dummy_block_hours,
        is_default_ics_dummy_min_gap_minutes, is_default_ics_dummy_title, is_default_ics_timezone, is_false,
        MAX_GENERATED_EPG_CHANNELS, MAX_GENERATED_EPG_DAYS_FUTURE, MAX_GENERATED_EPG_DAYS_PAST,
        MAX_GENERATED_EPG_DURATION_MINUTES, MAX_GENERATED_EPG_PATTERN_LENGTH, MAX_GENERATED_EPG_REGEX_SIZE,
        MAX_GENERATED_EPG_STRATEGIES, MAX_GENERATED_EPG_TEMPLATE_LENGTH,
    },
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::PatternTemplate,
    utils::is_blank_optional_string,
};
use chrono::format::{Item, StrftimeItems};
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, HashSet};

/// A value compiled from the settings. It is not a setting itself, so it never makes two settings differ.
#[derive(Debug, Clone)]
pub struct Compiled<T>(pub Option<T>);

impl<T> Default for Compiled<T> {
    fn default() -> Self { Self(None) }
}

impl<T> PartialEq for Compiled<T> {
    fn eq(&self, _other: &Self) -> bool { true }
}

/// The channel name a strategy reads.
#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EpgNameFieldDto {
    #[default]
    Caption,
    Name,
    Title,
}

impl EpgNameFieldDto {
    fn is_default(value: &Self) -> bool { *value == Self::default() }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GeneratedEpgSourceDto {
    /// The channels of this source, in the filter language of the targets.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filter: String,
    /// Day boundaries, block boundaries and the default for parsed times.
    #[serde(default = "default_ics_timezone", skip_serializing_if = "is_default_ics_timezone")]
    pub timezone: String,
    #[serde(default = "default_generated_epg_days_past", skip_serializing_if = "is_default_generated_epg_days_past")]
    pub days_past: u16,
    #[serde(
        default = "default_generated_epg_days_future",
        skip_serializing_if = "is_default_generated_epg_days_future"
    )]
    pub days_future: u16,
    #[serde(
        default = "default_generated_epg_max_channels",
        skip_serializing_if = "is_default_generated_epg_max_channels"
    )]
    pub max_channels: usize,
    /// Channel name and name pattern guides also apply to channels that have a real guide.
    #[serde(default, rename = "override", skip_serializing_if = "is_false")]
    pub override_epg: bool,
    /// Tried in this order, the first one that yields programmes wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub strategies: Vec<EpgStrategyDto>,
    #[serde(skip)]
    pub t_filter: Compiled<Filter>,
}

impl Default for GeneratedEpgSourceDto {
    fn default() -> Self {
        Self {
            filter: String::new(),
            timezone: default_ics_timezone(),
            days_past: default_generated_epg_days_past(),
            days_future: default_generated_epg_days_future(),
            max_channels: default_generated_epg_max_channels(),
            override_epg: false,
            strategies: Vec::new(),
            t_filter: Compiled::default(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EpgStrategyDto {
    /// Blocks of some hours titled from the channel name.
    ChannelName(ChannelNameStrategyDto),
    /// One event at the time found in the channel name.
    NamePattern(Box<NamePatternStrategyDto>),
    /// Fills the holes of a real guide.
    GapFill(GapFillStrategyDto),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChannelNameStrategyDto {
    #[serde(default, skip_serializing_if = "EpgNameFieldDto::is_default")]
    pub field: EpgNameFieldDto,
    /// Only channel names that match use this strategy.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub description: Option<String>,
    #[serde(
        default = "default_generated_epg_event_block_hours",
        skip_serializing_if = "is_default_generated_epg_event_block_hours"
    )]
    pub block_hours: u8,
    #[serde(skip)]
    pub t_regex: Compiled<Regex>,
}

impl Default for ChannelNameStrategyDto {
    fn default() -> Self {
        Self {
            field: EpgNameFieldDto::default(),
            pattern: None,
            title: None,
            description: None,
            block_hours: default_generated_epg_event_block_hours(),
            t_regex: Compiled::default(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NamePatternStrategyDto {
    #[serde(default, skip_serializing_if = "EpgNameFieldDto::is_default")]
    pub field: EpgNameFieldDto,
    /// Named groups: `start` (required), `end`, `date`, `tz`, `title` and free ones for the templates.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pattern: String,
    #[serde(
        default = "default_generated_epg_time_format",
        skip_serializing_if = "is_default_generated_epg_time_format"
    )]
    pub time_format: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub date_format: Option<String>,
    /// Without a value the timezone of the source applies.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub timezone: Option<String>,
    /// Abbreviations found in the `tz` group, mapped to IANA names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tz_aliases: BTreeMap<String, String>,
    #[serde(
        default = "default_generated_epg_duration_minutes",
        skip_serializing_if = "is_default_generated_epg_duration_minutes"
    )]
    pub duration_minutes: u16,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub description: Option<String>,
    /// Title of the filler before the event. Without it there is no filler before.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub upcoming_title: Option<String>,
    /// Title of the filler after the event. Without it there is no filler after.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub ended_title: Option<String>,
    #[serde(default = "default_ics_dummy_block_hours", skip_serializing_if = "is_default_ics_dummy_block_hours")]
    pub filler_block_hours: u8,
    #[serde(skip)]
    pub t_regex: Compiled<Regex>,
}

impl Default for NamePatternStrategyDto {
    fn default() -> Self {
        Self {
            field: EpgNameFieldDto::default(),
            pattern: String::new(),
            time_format: default_generated_epg_time_format(),
            date_format: None,
            timezone: None,
            tz_aliases: BTreeMap::new(),
            duration_minutes: default_generated_epg_duration_minutes(),
            title: None,
            description: None,
            upcoming_title: None,
            ended_title: None,
            filler_block_hours: default_ics_dummy_block_hours(),
            t_regex: Compiled::default(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GapFillStrategyDto {
    #[serde(default = "default_ics_dummy_title", skip_serializing_if = "is_default_ics_dummy_title")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "default_ics_dummy_block_hours", skip_serializing_if = "is_default_ics_dummy_block_hours")]
    pub block_hours: u8,
    #[serde(
        default = "default_ics_dummy_min_gap_minutes",
        skip_serializing_if = "is_default_ics_dummy_min_gap_minutes"
    )]
    pub min_gap_minutes: u16,
}

impl Default for GapFillStrategyDto {
    fn default() -> Self {
        Self {
            title: default_ics_dummy_title(),
            description: String::new(),
            block_hours: default_ics_dummy_block_hours(),
            min_gap_minutes: default_ics_dummy_min_gap_minutes(),
        }
    }
}

/// A piece of a title or description template.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum GuideTemplatePart<'a> {
    Literal(&'a str),
    /// The name inside `{...}`.
    Placeholder(&'a str),
}

/// Splits a template into text and `{name}` placeholders. A brace that does not enclose a name stays text.
pub fn guide_template_parts(template: &str) -> impl Iterator<Item = GuideTemplatePart<'_>> {
    let is_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '[' | ']');
    let placeholder_at = move |text: &str| {
        let inner = text.strip_prefix('{')?;
        let end = inner.find(|c: char| !is_name(c))?;
        (end > 0 && inner[end..].starts_with('}')).then_some(end)
    };
    let mut rest = template;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        if let Some(len) = placeholder_at(rest) {
            let name = &rest[1..=len];
            rest = &rest[len + 2..];
            return Some(GuideTemplatePart::Placeholder(name));
        }
        let end = rest
            .char_indices()
            .skip(1)
            .find(|&(index, c)| c == '{' && placeholder_at(&rest[index..]).is_some())
            .map_or(rest.len(), |(index, _)| index);
        let (literal, tail) = rest.split_at(end);
        rest = tail;
        Some(GuideTemplatePart::Literal(literal))
    })
}

fn refused(reason: impl Into<String>) -> TuliproxError { TuliproxError::ConfigEpg(reason.into()) }

fn check_timezone(field: &str, timezone: &str) -> Result<(), TuliproxError> {
    timezone
        .parse::<chrono_tz::Tz>()
        .map(|_| ())
        .map_err(|_| refused(format!("{field} '{timezone}' is not a valid IANA timezone")))
}

pub(super) fn check_block_hours(field: &str, block_hours: u8) -> Result<(), TuliproxError> {
    if block_hours == 0 || block_hours > 24 || 24 % block_hours != 0 {
        return Err(refused(format!("{field} must divide 24 evenly, got {block_hours}")));
    }
    Ok(())
}

/// Formatting a specifier that chrono does not know panics, so such a format is refused.
fn check_time_format(field: &str, format: &str) -> Result<(), TuliproxError> {
    if format.is_empty() || StrftimeItems::new(format).any(|item| matches!(item, Item::Error)) {
        return Err(refused(format!("{field} '{format}' is not a valid strftime format")));
    }
    Ok(())
}

/// Every placeholder needs a value: `name`, one of `extra` or a group of the pattern.
fn check_template(field: &str, template: &str, extra: &[&str], regex: Option<&Regex>) -> Result<(), TuliproxError> {
    if template.len() > MAX_GENERATED_EPG_TEMPLATE_LENGTH {
        return Err(refused(format!("{field} must not exceed {MAX_GENERATED_EPG_TEMPLATE_LENGTH} bytes")));
    }
    for part in guide_template_parts(template) {
        let GuideTemplatePart::Placeholder(name) = part else { continue };
        let is_group = regex.is_some_and(|regex| regex.capture_names().flatten().any(|group| group == name));
        if name != "name" && !extra.contains(&name) && !is_group {
            return Err(refused(format!("{field} has the unknown placeholder '{{{name}}}'")));
        }
    }
    Ok(())
}

fn compile_pattern(pattern: &str) -> Result<Regex, TuliproxError> {
    if pattern.len() > MAX_GENERATED_EPG_PATTERN_LENGTH {
        return Err(refused(format!("pattern must not exceed {MAX_GENERATED_EPG_PATTERN_LENGTH} bytes")));
    }
    RegexBuilder::new(pattern)
        .size_limit(MAX_GENERATED_EPG_REGEX_SIZE)
        .build()
        .map_err(|err| refused(format!("pattern is not a valid regular expression: {err}")))
}

fn non_blank(value: &mut Option<String>) { *value = value.take().filter(|value| !value.trim().is_empty()); }

impl ChannelNameStrategyDto {
    fn prepare(&mut self) -> Result<(), TuliproxError> {
        non_blank(&mut self.pattern);
        non_blank(&mut self.title);
        non_blank(&mut self.description);
        check_block_hours("block_hours", self.block_hours)?;
        self.t_regex = Compiled(self.pattern.as_deref().map(compile_pattern).transpose()?);
        let regex = self.t_regex.0.as_ref();
        if let Some(title) = self.title.as_deref() {
            check_template("title", title, &[], regex)?;
        }
        if let Some(description) = self.description.as_deref() {
            check_template("description", description, &[], regex)?;
        }
        Ok(())
    }
}

impl NamePatternStrategyDto {
    fn prepare(&mut self) -> Result<(), TuliproxError> {
        non_blank(&mut self.date_format);
        non_blank(&mut self.timezone);
        non_blank(&mut self.title);
        non_blank(&mut self.description);
        non_blank(&mut self.upcoming_title);
        non_blank(&mut self.ended_title);
        if self.pattern.is_empty() {
            return Err(refused("pattern is required"));
        }
        let regex = compile_pattern(&self.pattern)?;
        let has_group = |name: &str| regex.capture_names().flatten().any(|group| group == name);
        if !has_group("start") {
            return Err(refused("pattern needs a named group 'start'"));
        }
        check_time_format("time_format", &self.time_format)?;
        match self.date_format.as_deref() {
            Some(format) => check_time_format("date_format", format)?,
            None if has_group("date") => {
                return Err(refused("date_format is required when the pattern has a group 'date'"));
            }
            None => {}
        }
        if let Some(timezone) = self.timezone.as_mut() {
            *timezone = timezone.trim().to_string();
            check_timezone("timezone", timezone)?;
        }
        let mut seen_aliases = HashSet::with_capacity(self.tz_aliases.len());
        for (alias, timezone) in &mut self.tz_aliases {
            let normalized = alias.trim().to_uppercase();
            if normalized.is_empty() {
                return Err(refused("tz_aliases has an empty abbreviation"));
            }
            if !seen_aliases.insert(normalized) {
                return Err(refused(format!(
                    "tz_aliases has duplicate abbreviation '{}' (keys are matched case-insensitively)",
                    alias.trim()
                )));
            }
            *timezone = timezone.trim().to_string();
            check_timezone("tz_aliases", timezone)?;
        }
        if self.duration_minutes == 0 || self.duration_minutes > MAX_GENERATED_EPG_DURATION_MINUTES {
            return Err(refused(format!(
                "duration_minutes must be between 1 and {MAX_GENERATED_EPG_DURATION_MINUTES}"
            )));
        }
        check_block_hours("filler_block_hours", self.filler_block_hours)?;
        let templates = [
            ("title", &self.title),
            ("description", &self.description),
            ("upcoming_title", &self.upcoming_title),
            ("ended_title", &self.ended_title),
        ];
        for (field, template) in templates {
            if let Some(template) = template.as_deref() {
                check_template(field, template, &["time"], Some(&regex))?;
            }
        }
        self.t_regex = Compiled(Some(regex));
        Ok(())
    }
}

impl GapFillStrategyDto {
    fn prepare(&self) -> Result<(), TuliproxError> {
        check_block_hours("block_hours", self.block_hours)?;
        check_template("title", &self.title, &[], None)?;
        check_template("description", &self.description, &[], None)
    }
}

impl EpgStrategyDto {
    const fn type_name(&self) -> &'static str {
        match self {
            Self::ChannelName(_) => "channel_name",
            Self::NamePattern(_) => "name_pattern",
            Self::GapFill(_) => "gap_fill",
        }
    }

    fn prepare(&mut self) -> Result<(), TuliproxError> {
        match self {
            Self::ChannelName(strategy) => strategy.prepare(),
            Self::NamePattern(strategy) => strategy.prepare(),
            Self::GapFill(strategy) => strategy.prepare(),
        }
    }
}

impl GeneratedEpgSourceDto {
    /// Checks the settings and compiles the filter and the patterns.
    pub(super) fn prepare(&mut self, templates: Option<&[PatternTemplate]>) -> Result<(), TuliproxError> {
        self.filter = self.filter.trim().to_string();
        if self.filter.is_empty() {
            return Err(refused("generated.filter is required"));
        }
        // `get_filter` refuses `plugin.*` calls, there is no plugin host while the guide is built.
        let filter = get_filter(&self.filter, templates).map_err(|err| refused(format!("generated.filter: {err}")))?;
        self.t_filter = Compiled(Some(filter));
        self.timezone = self.timezone.trim().to_string();
        check_timezone("generated.timezone", &self.timezone)?;
        if self.days_past > MAX_GENERATED_EPG_DAYS_PAST {
            return Err(refused(format!("generated.days_past must not exceed {MAX_GENERATED_EPG_DAYS_PAST}")));
        }
        if self.days_future > MAX_GENERATED_EPG_DAYS_FUTURE {
            return Err(refused(format!("generated.days_future must not exceed {MAX_GENERATED_EPG_DAYS_FUTURE}")));
        }
        if self.max_channels == 0 || self.max_channels > MAX_GENERATED_EPG_CHANNELS {
            return Err(refused(format!("generated.max_channels must be between 1 and {MAX_GENERATED_EPG_CHANNELS}")));
        }
        if self.strategies.is_empty() || self.strategies.len() > MAX_GENERATED_EPG_STRATEGIES {
            return Err(refused(format!(
                "generated.strategies needs between 1 and {MAX_GENERATED_EPG_STRATEGIES} entries"
            )));
        }
        for (index, strategy) in self.strategies.iter_mut().enumerate() {
            let type_name = strategy.type_name();
            strategy
                .prepare()
                .map_err(|err| refused(format!("generated.strategies[{index}] ({type_name}): {}", err.message())))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
