//! Builds the guide of a channel without a real one from its name.
//!
//! [`capture`] reads the name once and keeps a small plan, [`expand`] turns the plan into programmes.

use crate::ics::{
    append_utf8_bounded,
    dummy::{build_block_ranges, check_block_hours, gap_programmes, merge_ranges, resolve_local_boundary},
};
use chrono::{DateTime, Days, NaiveTime};
use shared::{
    defaults::{DEFAULT_ICS_DUMMY_TITLE, MAX_GENERATED_EPG_TEMPLATE_LENGTH, MAX_GENERATED_EPG_TITLE_LENGTH},
    error::TuliproxError,
    model::{guide_template_parts, EpgProgramme, GuideTemplatePart},
    utils::Internable,
};
use std::sync::Arc;
use tuliprox_core::model::{
    ChannelNameStrategy, GuidePlan, GuideStrategy, GuideWindow, IcsDummyConfig, NamePatternStrategy,
};

mod time;

/// Why a strategy yields nothing for a channel name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMiss {
    /// The name is empty or does not match the pattern.
    Pattern,
    /// The time, date or timezone in the name cannot be read.
    Time,
    /// The event lies outside the window and there is no filler for it.
    Window,
}

/// The plan of `strategy` for the channel name `name`.
pub fn capture(name: &str, strategy: &GuideStrategy, window: &GuideWindow) -> Result<GuidePlan, CaptureMiss> {
    let name = name.trim();
    match strategy {
        GuideStrategy::ChannelName(strategy) => capture_blocks(name, strategy),
        GuideStrategy::NamePattern(strategy) => capture_event(name, strategy, window),
        GuideStrategy::GapFill(config) => Ok(GuidePlan::Gaps(gap_config(name, config))),
    }
}

/// Start and end of the window: local midnight of the first day to local midnight after the last one.
pub fn window_bounds(window: &GuideWindow) -> Result<(i64, i64), TuliproxError> {
    let invalid = || TuliproxError::ConfigEpg("generated EPG window is out of range".to_string());
    let today =
        DateTime::from_timestamp(window.now, 0).ok_or_else(invalid)?.with_timezone(&window.timezone).date_naive();
    let first = today.checked_sub_days(Days::new(u64::from(window.days_past))).ok_or_else(invalid)?;
    let end = today.checked_add_days(Days::new(u64::from(window.days_future) + 1)).ok_or_else(invalid)?;
    Ok((
        resolve_local_boundary(window.timezone, first.and_time(NaiveTime::MIN))?,
        resolve_local_boundary(window.timezone, end.and_time(NaiveTime::MIN))?,
    ))
}

fn window_blocks(window: &GuideWindow, block_hours: u8) -> Result<Vec<(i64, i64)>, TuliproxError> {
    check_block_hours(block_hours)?;
    let (start, end) = window_bounds(window)?;
    let local_date = |timestamp: i64| {
        DateTime::from_timestamp(timestamp, 0).map(|time| time.with_timezone(&window.timezone).date_naive())
    };
    let (Some(first), Some(last)) = (local_date(start), local_date(end - 1)) else {
        return Ok(Vec::new());
    };
    build_block_ranges(window.timezone, first, last, block_hours)
}

/// The programmes a plan adds to a channel with `real` programmes, sorted by start.
///
/// Blocks and events are only for channels whose real guide has nothing current or upcoming in the window, and
/// they never overlap what is left of it. Gap filling covers the holes of `real`.
pub fn expand(
    channel_id: &Arc<str>,
    plan: &GuidePlan,
    window: &GuideWindow,
    real: &[EpgProgramme],
) -> Result<Vec<EpgProgramme>, TuliproxError> {
    let (window_start, window_end) = window_bounds(window)?;
    let mut ranges: Vec<(i64, i64)> = real.iter().map(|programme| (programme.start, programme.stop)).collect();
    ranges.sort_unstable();
    let covered = merge_ranges(ranges, window_start, window_end);

    let mut programmes = match plan {
        GuidePlan::Gaps(config) => {
            let blocks = window_blocks(window, config.block_hours)?;
            return Ok(gap_programmes(&blocks, &covered, channel_id, config));
        }
        _ if covered.iter().any(|&(_, stop)| stop > window.now) => return Ok(Vec::new()),
        GuidePlan::Blocks { title, desc, block_hours } => window_blocks(window, *block_hours)?
            .into_iter()
            .map(|(start, stop)| programme(channel_id, start, stop, title, desc.as_ref()))
            .collect(),
        GuidePlan::Event { start, stop, title, desc, upcoming, ended, block_hours } => {
            let blocks = window_blocks(window, *block_hours)?;
            let mut programmes = Vec::with_capacity(blocks.len() + 2);
            if let Some(upcoming) = upcoming {
                programmes.extend(blocks.iter().filter_map(|&(block_start, block_stop)| {
                    let until = block_stop.min(*start);
                    (until > block_start).then(|| programme(channel_id, block_start, until, upcoming, None))
                }));
            }
            if *start < window_end && *stop > window_start {
                programmes.push(programme(channel_id, *start, *stop, title, desc.as_ref()));
            }
            if let Some(ended) = ended {
                programmes.extend(blocks.iter().filter_map(|&(block_start, block_stop)| {
                    let from = block_start.max(*stop);
                    (block_stop > from).then(|| programme(channel_id, from, block_stop, ended, None))
                }));
            }
            programmes
        }
    };

    programmes.retain(|generated| {
        let next = covered.partition_point(|&(_, stop)| stop <= generated.start);
        covered.get(next).is_none_or(|&(start, _)| start >= generated.stop)
    });
    Ok(programmes)
}

fn programme(channel_id: &Arc<str>, start: i64, stop: i64, title: &Arc<str>, desc: Option<&Arc<str>>) -> EpgProgramme {
    EpgProgramme::new_all(start, stop, Arc::clone(channel_id), Some(Arc::clone(title)), desc.map(Arc::clone), None)
}

/// Fills in the placeholders of `template`, cut to `max_bytes`.
fn render<'a>(template: &str, value: impl Fn(&str) -> &'a str, max_bytes: usize) -> String {
    let mut rendered = String::new();
    for part in guide_template_parts(template) {
        if rendered.len() >= max_bytes {
            break;
        }
        let text = match part {
            GuideTemplatePart::Literal(text) => text,
            GuideTemplatePart::Placeholder(name) => value(name),
        };
        append_utf8_bounded(&mut rendered, text, max_bytes);
    }
    rendered.trim().to_string()
}

/// A title, `fallback` when the template renders to nothing.
fn render_title<'a>(template: &str, value: impl Fn(&str) -> &'a str, fallback: &str) -> Arc<str> {
    let mut title = render(template, value, MAX_GENERATED_EPG_TITLE_LENGTH);
    if title.is_empty() {
        append_utf8_bounded(&mut title, fallback, MAX_GENERATED_EPG_TITLE_LENGTH);
    }
    title.intern()
}

fn render_optional<'a>(template: Option<&str>, value: impl Fn(&str) -> &'a str, max_bytes: usize) -> Option<Arc<str>> {
    let text = render(template?, value, max_bytes);
    (!text.is_empty()).then(|| text.intern())
}

fn capture_blocks(name: &str, strategy: &ChannelNameStrategy) -> Result<GuidePlan, CaptureMiss> {
    if name.is_empty() {
        return Err(CaptureMiss::Pattern);
    }
    let captures = match strategy.pattern.as_ref() {
        Some(pattern) => Some(pattern.captures(name).ok_or(CaptureMiss::Pattern)?),
        None => None,
    };
    let value = |key: &str| {
        let group = captures.as_ref().and_then(|captures| captures.name(key));
        group.map_or(if key == "name" { name } else { "" }, |group| group.as_str())
    };
    Ok(GuidePlan::Blocks {
        title: render_title(&strategy.title, value, name),
        desc: render_optional(strategy.description.as_deref(), value, MAX_GENERATED_EPG_TEMPLATE_LENGTH),
        block_hours: strategy.block_hours,
    })
}

fn capture_event(name: &str, strategy: &NamePatternStrategy, window: &GuideWindow) -> Result<GuidePlan, CaptureMiss> {
    let captures = Some(name)
        .filter(|name| !name.is_empty())
        .and_then(|name| strategy.pattern.captures(name))
        .ok_or(CaptureMiss::Pattern)?;
    let group = |key: &str| captures.name(key).map(|group| group.as_str().trim()).filter(|value| !value.is_empty());
    let found = time::EventText { start: group("start"), end: group("end"), date: group("date"), zone: group("tz") };
    let event = time::event_time(strategy, &found, window.now).ok_or(CaptureMiss::Time)?;

    let value = |key: &str| match captures.name(key) {
        Some(group) => group.as_str(),
        None if key == "name" => name,
        None if key == "time" => event.label.as_str(),
        None => "",
    };
    let upcoming = render_optional(strategy.upcoming_title.as_deref(), value, MAX_GENERATED_EPG_TITLE_LENGTH);
    let ended = render_optional(strategy.ended_title.as_deref(), value, MAX_GENERATED_EPG_TITLE_LENGTH);
    let (window_start, window_end) = window_bounds(window).map_err(|_| CaptureMiss::Window)?;
    if (event.stop <= window_start && ended.is_none()) || (event.start >= window_end && upcoming.is_none()) {
        return Err(CaptureMiss::Window);
    }
    Ok(GuidePlan::Event {
        start: event.start,
        stop: event.stop,
        title: render_title(&strategy.title, value, name),
        desc: render_optional(strategy.description.as_deref(), value, MAX_GENERATED_EPG_TEMPLATE_LENGTH),
        upcoming,
        ended,
        block_hours: strategy.filler_block_hours,
    })
}

/// The gap filling settings with `{name}` filled in. Fixed texts share the settings of the source.
fn gap_config(name: &str, config: &Arc<IcsDummyConfig>) -> Arc<IcsDummyConfig> {
    let is_fixed = |text: &str| !text.contains('{');
    if !config.title.trim().is_empty()
        && is_fixed(&config.title)
        && is_fixed(&config.description)
        && config.title.len() <= MAX_GENERATED_EPG_TITLE_LENGTH
    {
        return Arc::clone(config);
    }
    let value = |key: &str| if key == "name" { name } else { "" };
    let mut rendered = IcsDummyConfig::clone(config);
    rendered.title = render_title(&config.title, value, DEFAULT_ICS_DUMMY_TITLE).to_string();
    rendered.description = render(&config.description, value, MAX_GENERATED_EPG_TEMPLATE_LENGTH);
    Arc::new(rendered)
}

#[cfg(test)]
mod tests;
