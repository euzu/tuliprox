//! `playlist.loaded`: merge one batch of an input into its inventory and match it.
//!
//! The host splits one input load into calls of `plugins.batch_size` channels
//! and commits KV writes at the end of every call. The hook never changes the
//! playlist. It merges the live channels of the batch into a per-input
//! inventory, matches the batch's streams against the cached events, and
//! stores the results for the next reconcile.
//!
//! The inventory and the report are built across the batches of one pass: every
//! record carries the pass that last saw it, rows of a batch are updated without
//! dropping the rows another batch wrote, and the call that completes the pass
//! prunes what the pass no longer sees. An incomplete pass (the host aborted, a
//! call failed) prunes nothing; its records are replaced by the next pass that
//! completes.
//!
//! Work is bounded by a stream count and a time budget counted from hook entry,
//! so a large batch cannot overrun the hook deadline. Matching starts at the
//! rotation cursor of the batch it belongs to and wraps, so a batch larger than
//! the bound is covered over consecutive calls. The match generation advances
//! once per pass, not per call, so the matcher cache ages by passes.

use super::{
    by_league, cached_events, cached_pool, feed_terms_fingerprint, lifecycle_side, settings_fingerprint, window_days,
    INVENTORY_BUDGET_SECS, MATCH_BUDGET_SECS, MAX_INVENTORY_STREAMS, MAX_MATCH_STREAMS,
};
use crate::{
    cache,
    lifecycle::{identity::event_identity_text, KeywordSet},
    matching::{
        classifier::ClassifiedStream,
        detection::DetectionKeywords,
        feed::resolve_event_feed_side,
        matcher::{MatcherConfig, StreamMatcher},
        result::{MatchOutcome, ResultCategory},
        team_matcher::UserAlias,
    },
    settings::SourceSettings,
    state::{
        self,
        inventory::{self, InventoryStream},
        match_cache,
        matches::{self, MatchCategory, MatchReport, StreamMatch},
        passes::{self, PassState},
        plans, registry, user,
    },
    time, Settings,
};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

fn is_live(item_type: ItemType) -> bool {
    matches!(item_type, ItemType::Live | ItemType::LiveUnknown | ItemType::LiveHls | ItemType::LiveDash)
}

/// Whether a step that started at `started` has spent more than `budget_secs`.
///
/// The clock counts whole seconds and the step starts at an arbitrary moment
/// inside one, so `elapsed >= budget` can end the step at its first millisecond.
/// The comparison is exclusive: a step always gets its whole seconds.
fn budget_spent(now: i64, started: i64, budget_secs: i64) -> bool { now.saturating_sub(started) > budget_secs }

/// The host refuses a guide request with a longer channel id.
const MAX_GUIDE_ID_LEN: usize = 256;

/// The live channels of the configured groups in one batch, within the scan
/// budget. The cheap checks run first: the item type, then the group regex, then
/// the stream-name regex.
///
/// A stream in `held` plays in a channel. When the source no longer lists it, it
/// is recorded as excluded, so the reconciler sees the name it carries now.
#[allow(clippy::too_many_arguments)]
fn collect_inventory(
    source: &SourceSettings,
    input: &str,
    channels: &[Channel],
    held: &BTreeSet<String>,
    started: i64,
    pass: u64,
    scan_budget_secs: i64,
) -> (Vec<InventoryStream>, bool, bool) {
    let mut streams: Vec<InventoryStream> = Vec::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut truncated = false;
    let mut stopped = false;
    for (index, channel) in channels.iter().enumerate() {
        if index % 64 == 0 && budget_spent(clock::now_unix(), started, scan_budget_secs) {
            warn!("`{input}`: scanned {index} of {} channels of this batch", channels.len());
            stopped = true;
            break;
        }
        if !is_live(channel.item_type) {
            continue;
        }
        // A linear channel is listed by name, so the filters for event streams do
        // not apply to it. Without a guide id there is nothing to match.
        let epg_id = channel.epg_id.as_deref().map(str::trim).unwrap_or_default();
        let linear = (1..=MAX_GUIDE_ID_LEN).contains(&epg_id.len()) && source.is_linear(&channel.name);
        let excluded = !linear && (!source.allows_group(&channel.group) || !source.allows_name(&channel.name));
        if excluded && held.is_empty() {
            continue;
        }
        let provider_stream_id = channel.input_stream_id.trim();
        let stream_key = if provider_stream_id.is_empty() {
            format!("name:{}", channel.name.trim())
        } else {
            provider_stream_id.to_string()
        };
        if excluded && !held.contains(&stream_key) {
            continue;
        }
        let provider_stream_id = provider_stream_id.to_string();
        // A provider can list one id twice. A copy the source lists wins over one it filters.
        let known = seen.get(&stream_key).copied();
        if known.is_some_and(|position| excluded || !streams[position].excluded) {
            continue;
        }
        let stream = InventoryStream {
            stream_key,
            name: channel.name.trim().to_string(),
            group: channel.group.trim().to_string(),
            url: channel.url.trim().to_string(),
            provider_stream_id,
            input: input.to_string(),
            epg_id: if linear { epg_id.to_string() } else { String::new() },
            last_pass: pass,
            excluded,
        };
        if let Some(position) = known {
            streams[position] = stream;
            continue;
        }
        seen.insert(stream.stream_key.clone(), streams.len());
        streams.push(stream);
        if streams.len() >= MAX_INVENTORY_STREAMS {
            truncated = true;
            break;
        }
    }
    (streams, truncated, stopped)
}

/// Merges one batch into the stored inventory, keyed by stream key, and keeps
/// the merged total within [`MAX_INVENTORY_STREAMS`]. The cap keeps the records
/// of the running pass first, then the most recently seen: a stream of this
/// batch can never be pushed out by an older record. The number of records the
/// cap dropped is returned too, so the hook can report it.
fn merge_inventory(input: &str, batch: &[InventoryStream], pass: u64) -> Result<(Vec<InventoryStream>, usize), String> {
    let mut merged: BTreeMap<String, InventoryStream> = inventory::load(input)?
        .unwrap_or_default()
        .into_iter()
        .map(|stream| (stream.stream_key.clone(), stream))
        .collect();
    for stream in batch {
        let listed = |known: &InventoryStream| known.last_pass == pass && !known.excluded;
        if stream.excluded && merged.get(&stream.stream_key).is_some_and(listed) {
            continue;
        }
        let mut record = stream.clone();
        record.last_pass = pass;
        merged.insert(record.stream_key.clone(), record);
    }
    if merged.len() <= MAX_INVENTORY_STREAMS {
        return Ok((merged.into_values().collect(), 0));
    }
    let mut kept: Vec<InventoryStream> = merged.into_values().collect();
    kept.sort_by(|left, right| {
        right.last_pass.cmp(&left.last_pass).then_with(|| left.stream_key.cmp(&right.stream_key))
    });
    let dropped = kept.len().saturating_sub(MAX_INVENTORY_STREAMS);
    kept.truncate(MAX_INVENTORY_STREAMS);
    kept.sort_by(|left, right| left.stream_key.cmp(&right.stream_key));
    Ok((kept, dropped))
}

fn rank(category: ResultCategory) -> u8 {
    match category {
        ResultCategory::Matched => 3,
        ResultCategory::Excluded => 2,
        ResultCategory::Failed => 1,
        ResultCategory::Filtered => 0,
    }
}

fn best(outcomes: &[MatchOutcome]) -> Option<&MatchOutcome> {
    outcomes.iter().fold(None, |best: Option<&MatchOutcome>, outcome| match best {
        Some(current) if rank(current.category) >= rank(outcome.category) => Some(current),
        _ => Some(outcome),
    })
}

fn category_of(category: ResultCategory) -> MatchCategory {
    match category {
        ResultCategory::Matched => MatchCategory::Matched,
        ResultCategory::Excluded => MatchCategory::Excluded,
        ResultCategory::Failed => MatchCategory::Failed,
        ResultCategory::Filtered => MatchCategory::Filtered,
    }
}

fn reason_of(outcome: &MatchOutcome) -> Option<String> {
    outcome
        .filtered_reason
        .map(|reason| reason.as_str().to_string())
        .or_else(|| outcome.failed_reason.map(|reason| reason.as_str().to_string()))
        .or_else(|| outcome.excluded_reason.map(|reason| reason.as_str().to_string()))
}

/// What `build_record` reads besides the stream and its outcomes.
struct RecordContext<'a> {
    keywords: &'a KeywordSet,
    corrections: &'a user::Corrections,
    events: &'a BTreeMap<String, crate::model::Event>,
    aliases: &'a [UserAlias],
}

fn build_record(
    stream: &InventoryStream,
    input: &str,
    pass: u64,
    outcomes: &[MatchOutcome],
    classified: &ClassifiedStream,
    context: &RecordContext<'_>,
) -> StreamMatch {
    let RecordContext { keywords, corrections, events, aliases } = *context;
    let outcome = best(outcomes);
    let mut record = match outcome {
        Some(outcome) => StreamMatch {
            stream_key: stream.stream_key.clone(),
            stream_name: stream.name.clone(),
            group: stream.group.clone(),
            provider_stream_id: stream.provider_stream_id.clone(),
            input: input.to_string(),
            category: category_of(outcome.category),
            event_id: outcome.event.as_ref().map(|event| event.id.clone()),
            league: outcome
                .detected_league
                .clone()
                .or_else(|| outcome.event.as_ref().map(|event| event.league.clone())),
            match_method: outcome.match_method.map(|method| method.as_str().to_string()),
            segment: classified.card_segment.clone(),
            feed_side: lifecycle_side(outcome.feed_side),
            keyword: outcome.event.as_ref().and_then(|event| {
                keywords
                    .match_stream(
                        Some(&stream.stream_key),
                        &stream.name,
                        &event_identity_text(event),
                        None,
                        Some(&stream.group),
                    )
                    .map(|keyword| keyword.label)
            }),
            reason: reason_of(outcome),
            detail: outcome.detail.clone(),
            confidence: outcome.confidence,
            last_pass: pass,
        },
        None => StreamMatch {
            stream_key: stream.stream_key.clone(),
            stream_name: stream.name.clone(),
            group: stream.group.clone(),
            provider_stream_id: stream.provider_stream_id.clone(),
            input: input.to_string(),
            category: MatchCategory::Filtered,
            reason: Some("no_outcome".to_string()),
            last_pass: pass,
            ..StreamMatch::default()
        },
    };
    if let Some(target) = corrections.get(input, &stream.stream_key) {
        record.match_method = Some("user_corrected".to_string());
        record.detail = Some("user correction".to_string());
        record.confidence = 0.0;
        if target == user::IGNORE {
            record.category = MatchCategory::Filtered;
            record.event_id = None;
            record.league = None;
            record.keyword = None;
            record.feed_side = None;
            record.reason = Some("user_skipped".to_string());
        } else {
            record.category = MatchCategory::Matched;
            record.event_id = Some(target.to_string());
            record.reason = None;
            // League and keyword follow the pinned event, not the matcher's guess.
            let pinned = events.get(target);
            match pinned {
                Some(pinned) => {
                    record.feed_side = lifecycle_side(resolve_event_feed_side(classified, pinned, aliases));
                }
                None => {
                    record.feed_side = lifecycle_side(classified.feed_hint);
                }
            }
            record.league = pinned.map(|event| event.league.clone());
            record.keyword = pinned.and_then(|event| {
                keywords
                    .match_stream(
                        Some(&stream.stream_key),
                        &stream.name,
                        &event_identity_text(event),
                        None,
                        Some(&stream.group),
                    )
                    .map(|keyword| keyword.label)
            });
        }
    }
    record
}

/// The KV key of the rotation cursor of one batch of an input's pass.
#[must_use]
pub fn cursor_key(input: &str, batch_index: u32) -> String {
    format!("match:cursor:{}:{batch_index}", state::key_part(input))
}

/// Removes the rotation cursors of batch indexes a pass of `count` calls no
/// longer has. A pass that splits into fewer calls than an earlier one leaves
/// those keys behind otherwise.
fn drop_surplus_cursors(input: &str, count: u32) {
    let prefix = format!("match:cursor:{}:", state::key_part(input));
    for key in registry::keys_with_prefix(&prefix) {
        let index = key.strip_prefix(&prefix).and_then(|rest| rest.parse::<u32>().ok());
        if !index.is_some_and(|index| index >= count) {
            continue;
        }
        if let Err(err) = state::chunk::delete(&key).and_then(|()| registry::forget(&key)) {
            warn!("`{input}`: the stale cursor `{key}` could not be removed: {err}");
        }
    }
}

fn load_cursor(input: &str, batch_index: u32) -> usize {
    kv::get_json::<usize>(&cursor_key(input, batch_index)).ok().flatten().unwrap_or(0)
}

fn store_cursor(input: &str, batch_index: u32, cursor: usize) -> Result<(), String> {
    let key = cursor_key(input, batch_index);
    kv::set_json(&key, &cursor)?;
    registry::touch(&key, input)
}

/// The pass and limits one `playlist.loaded` call matches under.
struct BatchRun {
    /// The input's match generation, advanced once per pass.
    generation: u64,
    /// The id of the running pass.
    pass: u64,
    /// The position of this call in the pass, which names its rotation cursor.
    batch_index: u32,
    /// Whether this call completes the pass.
    complete: bool,
    /// Hook entry: the time budget runs from here.
    started: i64,
    max_streams: usize,
    budget_secs: i64,
}

/// How many renamed streams may run ahead of the next unchanged stream in one batch.
const PRIORITY_STREAK: usize = 3;

/// Builds the match order for one batch and returns `(order, unchanged)`.
///
/// Streams whose name changed since their row was written go ahead of unchanged
/// streams so a cut pass releases renamed slots first. To keep repeated renames
/// from starving unchanged streams, a renamed stream whose previous row is newer
/// than the oldest unchanged stream waits behind unchanged streams, and
/// first-time renames are interleaved with unchanged streams.
fn match_order(
    inventory: &[InventoryStream],
    merged: &BTreeMap<String, StreamMatch>,
    start: usize,
) -> (Vec<usize>, Vec<usize>) {
    let total = inventory.len();
    let mut unchanged = Vec::new();
    let mut changed = Vec::new();
    for step in 0..total {
        let index = (start + step) % total;
        let stream = &inventory[index];
        if merged.get(&stream.stream_key).is_some_and(|record| record.stream_name == stream.name) {
            unchanged.push(index);
        } else {
            changed.push(index);
        }
    }
    let Some(min_unchanged_pass) = unchanged
        .iter()
        .filter_map(|index| merged.get(&inventory[*index].stream_key).map(|record| record.last_pass))
        .min()
    else {
        return (changed, unchanged);
    };
    let (priority_changed, repeat_changed): (Vec<usize>, Vec<usize>) = changed.into_iter().partition(|index| {
        let previous_pass = merged.get(&inventory[*index].stream_key).map_or(0, |record| record.last_pass);
        previous_pass <= min_unchanged_pass
    });
    let mut order = Vec::with_capacity(total);
    let mut changed_iter = priority_changed.into_iter();
    let mut unchanged_iter = unchanged.iter().copied();
    loop {
        let mut pushed = false;
        for _ in 0..PRIORITY_STREAK {
            if let Some(index) = changed_iter.next() {
                order.push(index);
                pushed = true;
            } else {
                break;
            }
        }
        if let Some(index) = unchanged_iter.next() {
            order.push(index);
            pushed = true;
        }
        if !pushed {
            break;
        }
    }
    order.extend(repeat_changed);
    (order, unchanged)
}

/// Matches the streams of one batch starting at the batch's rotation cursor and
/// returns the merged report.
///
/// Streams whose name changed since their row was written go first, interleaved
/// so repeated renames cannot starve unchanged streams. At most
/// `max_streams` streams and `budget_secs` seconds counted from hook entry are
/// examined; the cursor then continues where this call stopped and
/// wraps. Rows this call did not examine are kept from the stored report; when
/// this call completes the pass, a row is kept only while its stream belongs to
/// the pass's inventory (`pass_keys`), so a stream the pass did not examine and
/// whose row is older still keeps it, while a stream that left the inventory
/// loses its row.
fn match_batch(
    settings: &Settings,
    source: &SourceSettings,
    input: &str,
    run: &BatchRun,
    inventory: &[InventoryStream],
    pass_keys: &BTreeSet<String>,
    now: i64,
) -> Result<MatchReport, String> {
    let tz = settings.timezone_or_utc();
    let Some(today) = time::local_date(&tz, now) else {
        warn!("`{input}`: the host clock reading {now} is outside the calendar, nothing is matched");
        return Ok(MatchReport { input: input.to_string(), generated_at: now, streams: Vec::new() });
    };
    let leagues = super::source_leagues(Some(source), settings);
    let lifecycle = settings.lifecycle();
    let days = window_days(settings, &tz, now);
    let (events, complete_schedule) = cached_pool(settings, &leagues, &tz, now);
    let pool = by_league(&events);
    let aliases = user::matcher_aliases()?;
    match_cache::invalidate_on_settings_change(&settings_fingerprint(settings))?;
    match_cache::invalidate_on_feed_terms_change(&feed_terms_fingerprint(settings))?;
    let stored_cache = match_cache::load(input)?;
    let keywords = DetectionKeywords::builtin();
    let data_fingerprint = cache::data_fingerprint(&leagues, &days);
    let loaded_leagues: BTreeSet<String> = leagues.iter().cloned().collect();
    let config = MatcherConfig {
        group_id: state::stable_id(input),
        generation: run.generation,
        search_leagues: leagues,
        user_tz: tz,
        sport_durations: lifecycle.timing.sport_durations.clone(),
        feed_home_terms: lifecycle.feed_separation.home_terms.clone(),
        feed_away_terms: lifecycle.feed_separation.away_terms.clone(),
        data_fingerprint,
        // A failure produced against a pool with missing days is not evidence
        // about the schedules: it must not be remembered.
        negative_cache_enabled: complete_schedule,
        ..MatcherConfig::default()
    };
    let identity = super::team_index(&events, &config.search_leagues);
    // The custom date pattern says where the date lives; the source's own
    // stream names say how it is written. Learning the format once, over the
    // whole batch, makes a declared date trusted instead of guessed.
    let mut custom_regex = source.custom_regex.clone();
    let stream_names: Vec<String> = inventory.iter().map(|stream| stream.name.clone()).collect();
    custom_regex.learn_date_format(&stream_names, today);
    let mut matcher = StreamMatcher::new(config, Some(identity), &aliases, keywords, pool, stored_cache)
        .with_custom_regex(custom_regex);
    let keyword_set = KeywordSet::new(&lifecycle.keywords);
    let corrections = user::corrections()?;

    let total = inventory.len();
    let start = if total == 0 { 0 } else { load_cursor(input, run.batch_index) % total };
    let previous = matches::load(input)?.unwrap_or_default();
    let mut merged: BTreeMap<String, StreamMatch> =
        previous.streams.into_iter().map(|record| (record.stream_key.clone(), record)).collect();
    // A provider slot keeps its id while the event in its name changes. Renamed
    // streams go ahead of unchanged ones, with fairness so repeated renames
    // cannot starve unchanged streams.
    let (order, unchanged) = match_order(inventory, &merged, start);
    let mut records = Vec::new();
    let mut examined = 0usize;
    let mut extra_events: Option<BTreeMap<String, crate::model::Event>> = None;
    for index in &order {
        // A 3 s match budget with a whole-second clock still gives at least two
        // seconds of matching, so the inclusive comparison is safe here.
        if examined >= run.max_streams || clock::now_unix().saturating_sub(run.started) >= run.budget_secs {
            warn!(
                "`{input}`: matched {examined} of {total} streams of this batch from index {start}; the rest waits \
                 for the next pass"
            );
            break;
        }
        let stream = &inventory[*index];
        let (outcomes, classified) =
            matcher.match_stream_classified(state::stream_id(&stream.stream_key), &stream.name, today);
        let pinned_events = match corrections.get(input, &stream.stream_key) {
            Some(target) if target != user::IGNORE && !events.contains_key(target) => {
                extra_events.get_or_insert_with(|| {
                    let extra_leagues: Vec<String> = settings
                        .all_league_codes()
                        .into_iter()
                        .filter(|league| !loaded_leagues.contains(league))
                        .collect();
                    if extra_leagues.is_empty() {
                        BTreeMap::new()
                    } else {
                        cached_events(settings, &extra_leagues, &tz, now)
                    }
                })
            }
            _ => &events,
        };
        let context = RecordContext {
            keywords: &keyword_set,
            corrections: &corrections,
            events: pinned_events,
            aliases: &aliases,
        };
        records.push(build_record(stream, input, run.pass, &outcomes, &classified, &context));
        examined += 1;
    }

    let mut cache = matcher.cache().clone();
    cache.purge_stale(run.generation);
    match_cache::save(input, &cache)?;
    // Only a batch that stopped early needs a cursor. A batch that examined its
    // whole inventory wraps to the first stream on its next call, and leaving the
    // key alone keeps the rotation of an earlier batch of the pass: the batches
    // are different slices of the input, so one cursor cannot serve them all.
    if examined < total {
        let examined_slice = &order[..examined];
        let next = unchanged
            .iter()
            .copied()
            .find(|index| !examined_slice.contains(index))
            .or_else(|| order.get(examined).copied());
        if let Some(next) = next {
            store_cursor(input, run.batch_index, next)?;
        }
    }

    for record in records {
        merged.insert(record.stream_key.clone(), record);
    }
    if run.complete {
        // Membership, not the row's pass: a stream of this pass's inventory whose
        // matching was cut keeps the row an earlier pass wrote for it.
        merged.retain(|key, _| pass_keys.contains(key));
    }
    Ok(MatchReport { input: input.to_string(), generated_at: now, streams: merged.into_values().collect() })
}

/// The `playlist.loaded` body with the production limits. The channels are
/// returned unchanged.
pub fn on_playlist_loaded_batch(
    settings: &Settings,
    input_name: &str,
    batch: LoadedBatch,
    channels: &[Channel],
) -> Result<Vec<ChannelChange>, String> {
    on_playlist_loaded_batch_with_limits(
        settings,
        input_name,
        batch,
        channels,
        MAX_MATCH_STREAMS,
        MATCH_BUDGET_SECS,
        INVENTORY_BUDGET_SECS,
    )
}

/// [`on_playlist_loaded_batch`] with explicit limits, for the tests that exercise
/// a cut call. The batch is merged into the inventory before matching in either
/// form.
pub fn on_playlist_loaded_batch_with_limits(
    settings: &Settings,
    input_name: &str,
    batch: LoadedBatch,
    channels: &[Channel],
    max_streams: usize,
    budget_secs: i64,
    scan_budget_secs: i64,
) -> Result<Vec<ChannelChange>, String> {
    let Some(source) = settings.source_for(input_name) else { return Ok(Vec::new()) };
    let input = input_name.trim();
    // The budget covers pool assembly, the scan and matching.
    let started = clock::now_unix();
    if batch.count == 0 {
        warn!("`{input}`: the host reported a pass without calls; nothing is loaded");
        return Ok(Vec::new());
    }
    let (batch_inventory, truncated, stopped) = collect_inventory(
        &source,
        input,
        channels,
        &plans::held_streams(input)?,
        started,
        batch.pass,
        scan_budget_secs,
    );
    if truncated {
        warn!("`{input}`: more than {MAX_INVENTORY_STREAMS} live streams match the source; the batch is cut");
    }
    if stopped {
        warn!("`{input}`: the inventory scan of this batch stopped at its time budget");
    }
    let mut state = match passes::load(input)? {
        Some(state) if state.pass == batch.pass => state,
        _ => {
            let generation = registry::next_generation(input)?;
            drop_surplus_cursors(input, batch.count);
            PassState::started(batch.pass, batch.count, generation)
        }
    };
    state.count = batch.count;
    // A batch whose scan stopped at the time budget, or was cut at the inventory
    // cap, did not see all its streams: it does not count towards a complete pass,
    // so the pass never prunes on its account.
    let saw_whole_batch = !stopped && !truncated;
    let complete = saw_whole_batch && state.record(batch.index);
    let (mut merged, dropped) = merge_inventory(input, &batch_inventory, batch.pass)?;
    if dropped > 0 {
        warn!(
            "`{input}`: the merged inventory holds {MAX_INVENTORY_STREAMS} streams at most; {dropped} stream(s) of \
             earlier batches were dropped"
        );
    }
    // The inventory is stored before matching: a cut match still leaves the
    // merged snapshot the reconciler reads.
    inventory::store(input, &merged)?;
    // An empty batch of a pass that a later call completes has nothing to match:
    // no pool is loaded, no matcher is built and the stored report is left as it
    // is.
    if batch_inventory.is_empty() && !complete {
        passes::store(input, &state)?;
        return Ok(Vec::new());
    }
    // The streams this pass's inventory holds, which decide the report prune. The
    // names of linear channels are not matched, so they have no row.
    let pass_keys: BTreeSet<String> = merged
        .iter()
        .filter(|stream| stream.last_pass == batch.pass && stream.epg_id.is_empty() && !stream.excluded)
        .map(|stream| stream.stream_key.clone())
        .collect();
    let named_streams: Vec<InventoryStream> =
        batch_inventory.into_iter().filter(|stream| stream.epg_id.is_empty() && !stream.excluded).collect();
    let now = clock::now_unix();
    let run = BatchRun {
        generation: state.generation,
        pass: batch.pass,
        batch_index: batch.index,
        complete,
        started,
        max_streams,
        budget_secs,
    };
    let report = match_batch(settings, &source, input, &run, &named_streams, &pass_keys, now)?;
    matches::store(&report)?;
    if complete {
        // Only a pass that completed all its calls and stored its report prunes:
        // the records of earlier passes are gone. The prune is stored only when
        // it removed something.
        let before = merged.len();
        merged.retain(|stream| stream.last_pass == batch.pass);
        if merged.len() != before {
            inventory::store(input, &merged)?;
        }
    }
    passes::store(input, &state)?;
    if complete {
        // The pass runs after its update built the event channels; changed matches or
        // rotated playback URLs need one more build, from the stored playlists.
        if let Err(err) = super::follow_up::after_pass(settings, input, &report, &merged) {
            warn!("`{input}`: the follow-up playlist update check failed: {err}");
        }
    }
    Ok(Vec::new())
}

/// One complete `playlist.loaded` pass over `channels`, for the tests and code
/// that already hold the whole input. Repeated loads of one input need distinct
/// `LoadedBatch` values; the host mints them.
#[cfg(test)]
pub fn on_playlist_loaded(
    settings: &Settings,
    input_name: &str,
    channels: &[Channel],
) -> Result<Vec<ChannelChange>, String> {
    on_playlist_loaded_batch(settings, input_name, LoadedBatch { pass: 1, index: 0, count: 1 }, channels)
}

/// The number of streams a source's inventory holds.
#[must_use]
pub fn inventory_len(input: &str) -> usize {
    inventory::load(input).ok().flatten().map_or(0, |streams| streams.iter().filter(|stream| !stream.excluded).count())
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn a_one_second_budget_needs_two_whole_seconds_on_the_clock() {
        assert!(
            !budget_spent(1_001, 1_000, 1),
            "one tick past the second boundary is a millisecond, not a spent second"
        );
        assert!(budget_spent(1_002, 1_000, 1));
        assert!(!budget_spent(1_000, 1_000, 0), "a zero budget still allows the whole batch");
        assert!(budget_spent(1_000, 1_000, -1), "a negative budget allows nothing");
    }

    #[test]
    fn the_merged_inventory_cap_keeps_the_current_pass_first() {
        mock::reset();
        mock::set_now(1_000);
        let stored: Vec<InventoryStream> = (0..MAX_INVENTORY_STREAMS)
            .map(|index| InventoryStream { stream_key: format!("{index:05}"), ..InventoryStream::default() })
            .collect();
        inventory::store("Provider A", &stored).expect("the mock store accepts the inventory");
        let batch = [
            InventoryStream { stream_key: "99998".to_string(), last_pass: 2, ..InventoryStream::default() },
            InventoryStream { stream_key: "99999".to_string(), last_pass: 2, ..InventoryStream::default() },
        ];

        let (merged, dropped) = merge_inventory("Provider A", &batch, 2).expect("the merge reads the inventory");
        assert_eq!(dropped, 2, "two older records are dropped");
        assert_eq!(merged.len(), MAX_INVENTORY_STREAMS);
        assert!(merged.iter().any(|stream| stream.stream_key == "99998" && stream.last_pass == 2));
        assert!(merged.iter().any(|stream| stream.stream_key == "99999" && stream.last_pass == 2));
        assert!(merged.iter().filter(|stream| stream.last_pass == 2).count() == 2, "the batch survives the cap");
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;
    use crate::{
        lifecycle::ExceptionKeyword,
        matching::{classifier::ClassifyOptions, result::MatchMethod},
        model::Event as MatchEvent,
    };
    use tuliprox_plugin_sdk::mock;

    fn stream(name: &str) -> InventoryStream {
        InventoryStream {
            stream_key: "10".to_string(),
            name: name.to_string(),
            group: "Sports".to_string(),
            ..InventoryStream::default()
        }
    }

    fn event(id: &str, league: &str) -> MatchEvent {
        MatchEvent { id: id.to_string(), league: league.to_string(), name: id.to_string(), ..MatchEvent::default() }
    }

    fn four_k() -> KeywordSet {
        KeywordSet::new(&[ExceptionKeyword {
            label: "4K".to_string(),
            terms: vec!["4k".to_string()],
            enabled: true,
            ..ExceptionKeyword::default()
        }])
    }

    fn record(
        stream: &InventoryStream,
        outcomes: &[MatchOutcome],
        keywords: &KeywordSet,
        events: &BTreeMap<String, MatchEvent>,
    ) -> StreamMatch {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 29).expect("the date is valid");
        let classified = crate::matching::classifier::classify_stream(&stream.name, &ClassifyOptions::new(today));
        let corrections = user::corrections().expect("the corrections read");
        build_record(
            stream,
            "Provider A",
            1,
            outcomes,
            &classified,
            &RecordContext { keywords, corrections: &corrections, events, aliases: &[] },
        )
    }

    #[test]
    fn a_pin_takes_league_and_keyword_from_the_pinned_event() {
        mock::reset();
        let stream = stream("Special 4K Feed");
        let events: BTreeMap<String, MatchEvent> = [("evt-1".to_string(), event("evt-1", "nba"))].into();
        user::set_correction("Provider A", "10", Some("evt-1")).expect("the correction is stored");

        let pinned = record(&stream, &[], &four_k(), &events);
        assert_eq!(pinned.event_id.as_deref(), Some("evt-1"));
        assert_eq!(pinned.league.as_deref(), Some("nba"));
        assert_eq!(pinned.keyword.as_deref(), Some("4K"));

        let unknown = record(&stream, &[], &four_k(), &BTreeMap::new());
        assert_eq!(unknown.event_id.as_deref(), Some("evt-1"));
        assert_eq!(unknown.league, None, "an event outside the pool has no league to claim");
        assert_eq!(unknown.keyword, None);
    }

    #[test]
    fn an_ignore_correction_clears_the_league_and_keyword_of_the_matcher() {
        mock::reset();
        let stream = stream("Special 4K Feed");
        let wrong = event("evt-9", "nfl");
        let outcomes = [MatchOutcome::matched(MatchMethod::Cache, wrong)];
        let events: BTreeMap<String, MatchEvent> = BTreeMap::new();

        let before = record(&stream, &outcomes, &four_k(), &events);
        assert_eq!(before.league.as_deref(), Some("nfl"));
        assert_eq!(before.keyword.as_deref(), Some("4K"));

        user::set_correction("Provider A", "10", Some("ignore")).expect("the correction is stored");
        let ignored = record(&stream, &outcomes, &four_k(), &events);
        assert_eq!(ignored.event_id, None);
        assert_eq!(ignored.category, MatchCategory::Filtered);
        assert_eq!(ignored.league, None);
        assert_eq!(ignored.keyword, None);
    }
}
