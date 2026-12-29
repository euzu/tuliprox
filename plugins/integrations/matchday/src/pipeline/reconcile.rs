//! `playlist.managed-channels` (v1.1): plan, number, render and return the
//! event channels of one destination.
//!
//! The reconciler is a pure function of the KV store and the host clock. It
//! reads the match results the loaded hook left behind, joins them with the
//! inventory and the cached events, plans the lifecycle, numbers the channels,
//! renders names and programmes through the templates, and stores the plan for
//! the next run. It never calls the network.
//!
//! A bad input or event is skipped with a log line; only a KV failure that
//! makes the result unreliable is returned as an error, so the host keeps the
//! last good snapshot.

use super::{
    cached_events, channel_number,
    guide_titles::{match_titles, stream_of_event, LinearChannel, TitleMatchInput},
    lifecycle_side, source_leagues, Renderer, MAX_CHANNELS, MAX_PROGRAMMES,
};
use crate::{
    cache,
    lifecycle::{
        identity::base_event_id, plan_channels, KeywordSet, LifecycleInput, LifecyclePlan, MatchedStream,
        PlannedChannel, PreviousChannel, StreamMatchType,
    },
    logos,
    matching::{
        classifier::classify_stream, detection::DetectionKeywords, feed::resolve_event_feed_side,
        matcher::classify_options_for, result::MatchMethod, team_matcher::UserAlias,
    },
    numbering,
    settings::FallbackStreams,
    state::{
        fingerprint,
        inventory::{self, InventoryStream},
        key_part,
        matches::{self, MatchCategory},
        plans::{self, PlanState, StoredChannel, StoredMember},
        registry, user,
    },
    team::{self, TeamCatalog, TeamPlanInput},
    Settings,
};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

const KIND_INPUT: &str = "input";
const KIND_TARGET: &str = "target";

/// The host allows the hook 5 s. Rendering stops this far into the call, so the
/// stored plan, the logo pass and the answer still fit.
const HOOK_BUDGET_SECS: i64 = 4;

/// Matching guide titles stops this far into the call and leaves the rest to rendering.
const GUIDE_BUDGET_SECS: i64 = 2;

/// Whether the hook has spent its rendering budget.
fn rendering_budget_spent(deadline_unix: i64) -> bool { clock::now_unix() >= deadline_unix }

/// Whether the numbering settings of this run differ from the last run's.
///
/// A layout setting only takes effect at a full re-layout: in the sticky modes
/// a locked channel keeps its number until then. A changed signature therefore
/// arms the one-shot re-layout. A missing signature with a stored plan arms it
/// too: the plan's numbers were laid out under settings nobody recorded any
/// more. The first run has no plan and no numbers to re-grid.
fn relayout_armed(stored: Option<&str>, current: &str, plan_exists: bool) -> bool {
    stored.map_or(plan_exists, |stored| stored != current)
}

fn destination(req: &ManagedChannelRequest) -> (&'static str, &str) {
    match req.kind {
        DestinationKind::Input => (KIND_INPUT, req.name.trim()),
        DestinationKind::Target => (KIND_TARGET, req.name.trim()),
    }
}

/// The live entry for `stream_key` under its own input.
///
/// A stream key is unique only within its input; the same key in another input
/// is a different stream, so it never stands in for this one.
fn lookup_stream<'a>(
    inventories: &'a BTreeMap<String, BTreeMap<String, InventoryStream>>,
    input_name: &str,
    stream_key: &str,
) -> Option<&'a InventoryStream> {
    inventories.get(input_name).and_then(|inventory| inventory.get(stream_key))
}

/// Whether a stream a channel held may still carry the channel's event.
///
/// A provider reuses its slots: the stream id stays while the event in the name
/// changes. A held stream under another name is another event unless this run
/// matched it again. A stream the provider no longer lists keeps its place.
fn still_carries_event(
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    member: &StoredMember,
) -> bool {
    lookup_stream(inventories, &member.input, &member.stream_key).is_none_or(|current| current.name == member.name)
}

/// The previous channels with only the streams that may still carry their event.
///
/// A stream that this run matched to the event again, or that the user pinned to
/// it, keeps its place in the order whatever its name is now.
fn previous_channels(
    state: &PlanState,
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    streams: &[MatchedStream],
    corrections: &user::Corrections,
) -> Vec<PreviousChannel> {
    let matched: BTreeSet<(&str, &str, &str)> = streams
        .iter()
        .map(|stream| (stream.input_name.as_str(), stream.stream_key.as_str(), stream.event_id.as_str()))
        .collect();
    let mut state = state.clone();
    for channel in &mut state.channels {
        let events = [channel.event_id.as_str(), base_event_id(&channel.event_id)];
        channel.members.retain(|member| {
            let (input, key) = (member.input.as_str(), member.stream_key.as_str());
            let keep = still_carries_event(inventories, member)
                || events.iter().any(|event| matched.contains(&(input, key, *event)))
                || corrections.get(input, key).is_some_and(|target| events.contains(&target));
            if !keep {
                debug!("channel `{}` lets go of stream `{key}`: its name changed", channel.id);
            }
            keep
        });
    }
    state.previous()
}

fn resolve_members(
    channel: &PlannedChannel,
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    previous: Option<&PlanState>,
) -> Vec<StoredMember> {
    let previous_channel = previous.and_then(|state| state.channel(&channel.id));
    let mut members = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for member in &channel.members {
        if !seen.insert((member.input_name.clone(), member.stream_key.clone())) {
            continue;
        }
        // Prefer the live entry over the stored member, whose URL may be stale.
        let current = lookup_stream(inventories, &member.input_name, &member.stream_key);
        let stored = current
            .map(|item| StoredMember {
                stream_key: item.stream_key.clone(),
                input: item.input.clone(),
                url: item.url.clone(),
                name: item.name.clone(),
                provider_stream_id: item.provider_stream_id.clone(),
            })
            .or_else(|| {
                previous_channel
                    .and_then(|stored| {
                        stored.members.iter().find(|candidate| {
                            candidate.input == member.input_name && candidate.stream_key == member.stream_key
                        })
                    })
                    .cloned()
            });
        match stored {
            Some(member) => members.push(member),
            None => debug!("channel `{}` lost stream `{}` and no earlier plan holds it", channel.id, member.stream_key),
        }
    }
    members
}

fn stored_channel(
    channel: &PlannedChannel,
    members: &[StoredMember],
    name: &str,
    plan: &LifecyclePlan,
) -> StoredChannel {
    let locked = plan
        .numbering
        .assignments
        .iter()
        .find(|assignment| assignment.id == channel.id)
        .is_some_and(|assignment| assignment.locked);
    StoredChannel {
        id: channel.id.clone(),
        event_id: channel.event_id.clone(),
        segment: channel.segment.clone(),
        keyword: channel.keyword.clone(),
        feed_side: channel.feed_side,
        feed_team_id: channel.feed_team_id.clone(),
        number: channel.number,
        locked,
        members: members.to_vec(),
        create_at_unix: Some(channel.create_at_unix),
        end_at_unix: Some(channel.end_at_unix),
        delete_at_unix: channel.delete_at_unix,
        name: name.to_string(),
        group: channel.group.clone(),
    }
}

/// What one plan's event channels emitted.
struct Emitted {
    channels: Vec<ManagedChannelV11>,
    programmes: Vec<EpgProgrammeV11>,
    /// Every planned channel, including those past the emission cap: the plan is
    /// what the next run reads numbers and members from.
    stored: Vec<StoredChannel>,
    games: BTreeMap<String, Vec<StoredMember>>,
    capped: bool,
    /// Channels whose programmes were not rendered because the hook budget ran out.
    rendering_stopped: usize,
}

/// Plans, numbers and renders the event channels of `plan` within the host
/// limits. Past `max_channels` the emission stops, but every later channel keeps
/// its stored plan entry.
#[allow(clippy::too_many_arguments)]
fn emit_event_channels(
    renderer: &Renderer,
    plan: &LifecyclePlan,
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    previous: Option<&PlanState>,
    mode: FallbackStreams,
    max_channels: usize,
    max_programmes: usize,
    render_deadline: i64,
) -> Emitted {
    let mut channels: Vec<ManagedChannelV11> = Vec::new();
    let mut programmes: Vec<EpgProgrammeV11> = Vec::new();
    let mut stored: Vec<StoredChannel> = Vec::new();
    let mut capped = false;
    // The members of each planned event channel, by event id: a managed team
    // channel reuses the streams of the team's current game.
    let mut games: BTreeMap<String, Vec<StoredMember>> = BTreeMap::new();
    let mut channel_cap_hit = false;
    let mut rendering_stopped = 0usize;

    for channel in &plan.channels {
        let epg_id = channel.id.clone();
        let members = resolve_members(channel, inventories, previous);
        if members.is_empty() {
            warn!("channel `{}` has no stream left to play; skipping it", channel.id);
            continue;
        }
        games.entry(channel.event_id.clone()).or_insert_with(|| members.clone());
        let name_rendered = renderer.channel_name(channel);
        let logo = renderer.channel_logo(channel).unwrap_or_default();
        if !channel_cap_hit {
            for (index, member) in members.iter().enumerate() {
                if mode == FallbackStreams::BestOnly && index > 0 {
                    break;
                }
                if channels.len() >= max_channels {
                    warn!("more than {max_channels} managed channels; the rest is not emitted");
                    capped = true;
                    channel_cap_hit = true;
                    break;
                }
                let id = match mode {
                    FallbackStreams::BestOnly => channel.id.clone(),
                    FallbackStreams::Failover => format!("{}#{index}", channel.id),
                };
                let failover_group = (mode == FallbackStreams::Failover).then(|| channel.id.clone());
                channels.push(ManagedChannelV11 {
                    id,
                    source_input: member.input.clone(),
                    value: Channel {
                        handle: 0,
                        name: name_rendered.clone(),
                        title: String::new(),
                        group: channel.group.clone(),
                        url: member.url.clone(),
                        epg_id: Some(epg_id.clone()),
                        logo: logo.clone(),
                        chno: if index == 0 { channel_number(channel.number) } else { None },
                        item_type: ItemType::Live,
                        cluster: Cluster::Live,
                        input_name: member.input.clone(),
                        input_stream_id: member.provider_stream_id.clone(),
                        extra: Vec::new(),
                    },
                    failover_group,
                });
            }
        }
        if channel_cap_hit {
            // Only the emission stops: every later channel keeps its plan entry,
            // so its number and streams survive until the host limit lifts.
        } else if programmes.len() >= max_programmes {
            capped = true;
        } else if rendering_budget_spent(render_deadline) {
            // The channels are still emitted; only their programmes are left to the
            // next run, so the answer stays inside the host deadline.
            rendering_stopped += 1;
        } else {
            let rendered = renderer.programmes(channel, &epg_id);
            let room = max_programmes - programmes.len();
            if rendered.len() > room {
                capped = true;
                programmes.extend(rendered.into_iter().take(room));
            } else {
                programmes.extend(rendered);
            }
        }
        stored.push(stored_channel(channel, &members, &name_rendered, plan));
    }

    if rendering_stopped > 0 {
        warn!(
            "the hook's {HOOK_BUDGET_SECS} s time budget is spent; {rendering_stopped} channel(s) were emitted \
             without programmes"
        );
    }
    Emitted { channels, programmes, stored, games, capped, rendering_stopped }
}

/// The linear channels of the target's inputs that show an event by their guide.
/// A channel the user corrected to "ignore" stays out.
fn linear_streams(
    settings: &Settings,
    target: &str,
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    corrections: &user::Corrections,
    events: &BTreeMap<String, crate::model::Event>,
    hook_started: i64,
) -> Result<Vec<MatchedStream>, String> {
    let mut channels = Vec::new();
    let mut pinned = Vec::new();
    let keywords = KeywordSet::new(&settings.lifecycle().keywords);
    for (input, inventory) in inventories {
        let Some(source) = settings.source_for(input).filter(|source| !source.linear.is_empty()) else { continue };
        let leagues = if source.leagues.is_empty() { settings.league_codes() } else { source.leagues };
        for stream in inventory.values() {
            if stream.epg_id.is_empty() || !source.linear.matches(&stream.name) {
                continue;
            }
            match corrections.get(input, &stream.stream_key) {
                None => channels.push(LinearChannel { stream, leagues: leagues.clone() }),
                // A user's choice replaces the guide. An ignored channel names no event.
                Some(event_id) => {
                    pinned.extend(events.get(event_id).map(|event| stream_of_event(&keywords, stream, event, None)))
                }
            }
        }
    }
    if channels.is_empty() {
        return Ok(pinned);
    }
    let aliases = user::matcher_aliases()?;
    let input = TitleMatchInput {
        settings,
        target,
        events,
        aliases: &aliases,
        now: hook_started,
        deadline_unix: hook_started.saturating_add(GUIDE_BUDGET_SECS),
    };
    pinned.extend(match_titles(&input, &channels));
    Ok(pinned)
}

/// The previous channels without members the user ignored or pinned to another
/// event. A running game keeps its other members.
fn without_corrected(
    state: &PlanState,
    inventories: &BTreeMap<String, BTreeMap<String, InventoryStream>>,
    streams: &[MatchedStream],
    corrections: &user::Corrections,
) -> Vec<PreviousChannel> {
    let mut channels = previous_channels(state, inventories, streams, corrections);
    for channel in &mut channels {
        let event_id = channel.event_id.as_str();
        channel.members.retain(|member| {
            corrections
                .get(&member.input, &member.stream_key)
                .is_none_or(|target| target == event_id || target == base_event_id(event_id))
        });
    }
    channels
}

/// The `reconcile` body.
pub fn reconcile(settings: &Settings, req: &ManagedChannelRequest) -> Result<ManagedChannelResult, String> {
    let hook_started = clock::now_unix();
    let now = hook_started;
    let tz = settings.timezone_or_utc();
    let lifecycle = settings.lifecycle();
    let mode = settings.fallback_streams();
    let (kind, name) = destination(req);

    let previous = plans::load(kind, name)?;
    let numbering_key = format!("numbering:{kind}:{}", key_part(name));
    let numbering_signature = numbering::settings_fingerprint(&lifecycle.numbering);
    let stored_signature = fingerprint::load_at(&numbering_key)?;
    let corrections = user::corrections()?;
    let all_events = cached_events(settings, &settings.all_league_codes(), &tz, now);
    let today = crate::time::local_date(&tz, now);
    let mut aliases: Option<Vec<UserAlias>> = None;

    let mut inventories: BTreeMap<String, BTreeMap<String, InventoryStream>> = BTreeMap::new();
    let mut streams: Vec<MatchedStream> = Vec::new();
    let seen = registry::seen_entries();
    for raw_input in &req.inputs {
        if raw_input.trim().is_empty() {
            continue;
        }
        // The hooks keyed their data by the spelling the host gave them; a request
        // that spells the input differently reads the same data.
        let input = registry::resolve_input_name(&seen, raw_input);
        let input = input.as_str();
        if inventories.keys().any(|resolved| resolved.eq_ignore_ascii_case(input)) {
            continue;
        }
        let inventory: BTreeMap<String, InventoryStream> = inventory::load(input)?
            .unwrap_or_default()
            .into_iter()
            .map(|stream| (stream.stream_key.clone(), stream))
            .collect();
        let report = matches::load(input)?.unwrap_or_default();
        let mut source_context: Option<(Option<crate::settings::SourceSettings>, Vec<String>)> = None;
        for record in &report.streams {
            // A correction outlives the report that recorded it. Once the user
            // deletes it, the stored row describes a match nobody asked for any
            // more; it stays out until the next match pass rewrites the report.
            if record.match_method.as_deref() == Some(crate::matching::result::MatchMethod::UserCorrected.as_str())
                && !corrections.contains(input, &record.stream_key)
            {
                debug!(
                    "`{input}`: stream `{}` carries a correction that no longer exists; skipping it until the next pass",
                    record.stream_key
                );
                continue;
            }
            let mut event_id = record.event_id.clone();
            let mut matched = record.category == MatchCategory::Matched && event_id.is_some();
            let mut live_correction = false;
            // A correction added since the last pass applies at once to every stream
            // the report still lists; a stream it does not list waits for its row.
            if let Some(target) = corrections.get(input, &record.stream_key) {
                if target == user::IGNORE {
                    continue;
                }
                live_correction = record.event_id.as_deref() != Some(target)
                    || record.match_method.as_deref() != Some(MatchMethod::UserCorrected.as_str());
                event_id = Some(target.to_string());
                matched = true;
            }
            let Some(event_id) = event_id.filter(|_| matched) else { continue };
            if !all_events.contains_key(&event_id) {
                debug!(
                    "`{input}`: stream `{}` matches event `{event_id}`, which is not cached; skipping it",
                    record.stream_key
                );
                continue;
            }
            let Some(item) = inventory.get(&record.stream_key) else {
                debug!("`{input}`: match result for stream `{}` has no inventory entry", record.stream_key);
                continue;
            };
            // The row describes the name it was made for. Only a correction holds for
            // the stream whatever it is called.
            if (item.excluded || item.name != record.stream_name)
                && corrections.get(input, &record.stream_key).is_none()
            {
                debug!("`{input}`: stream `{}` changed since it was matched; skipping it", record.stream_key);
                continue;
            }
            let event = all_events.get(&event_id);
            let mut feed_side = record.feed_side;
            if live_correction {
                if let (Some(event), Some(today)) = (event, today) {
                    let alias_slice = aliases.get_or_insert_with(|| match user::matcher_aliases() {
                        Ok(loaded) => loaded,
                        Err(err) => {
                            warn!("aliases could not be read for corrected feed side; continuing without them: {err}");
                            Vec::new()
                        }
                    });
                    let (source, leagues) = source_context.get_or_insert_with(|| {
                        let source = settings.source_for(input);
                        let leagues = source_leagues(source.as_ref(), settings);
                        (source, leagues)
                    });
                    let options = classify_options_for(
                        today,
                        leagues,
                        DetectionKeywords::builtin(),
                        source.as_ref().map(|source| &source.custom_regex),
                        &lifecycle.feed_separation.home_terms,
                        &lifecycle.feed_separation.away_terms,
                    );
                    let classified = classify_stream(&item.name, &options);
                    feed_side = lifecycle_side(resolve_event_feed_side(&classified, event, alias_slice));
                }
            }
            let feed_team_id = feed_side.and_then(|side| {
                event.map(|event| match side {
                    crate::lifecycle::identity::FeedSide::Home => event.home.id.clone(),
                    crate::lifecycle::identity::FeedSide::Away => event.away.id.clone(),
                })
            });
            let local_broadcast = event.and_then(crate::lifecycle::ordering::has_local_broadcast);
            streams.push(MatchedStream {
                stream_key: record.stream_key.clone(),
                input_name: input.to_string(),
                group: item.group.clone(),
                stream_name: item.name.clone(),
                url: item.url.clone(),
                event_id,
                segment: record.segment.clone(),
                feed_side,
                feed_team_id,
                keyword: record.keyword.clone(),
                match_type: StreamMatchType::Event,
                match_method: record.match_method.clone(),
                program_title: None,
                local_broadcast,
            });
        }
        inventories.insert(input.to_string(), inventory);
    }

    if kind == KIND_TARGET {
        streams.extend(linear_streams(settings, name, &inventories, &corrections, &all_events, hook_started)?);
    }

    let previous_plan = previous
        .as_ref()
        .map(|state| without_corrected(state, &inventories, &streams, &corrections))
        .unwrap_or_default();
    let input_state = LifecycleInput {
        streams,
        events: all_events,
        previous: previous_plan,
        occupied_numbers: BTreeSet::new(),
        now_unix: now,
        last_reset_unix: previous.as_ref().and_then(|state| state.last_reset_unix),
        relayout_pending: previous.as_ref().is_some_and(|state| state.relayout_pending)
            || relayout_armed(stored_signature.as_deref(), &numbering_signature, previous.is_some()),
        settings: lifecycle.clone(),
    };
    let plan = plan_channels(input_state);
    if !plan.dropped.is_empty() {
        debug!("`{name}`: {} stream(s) dropped by the lifecycle plan", plan.dropped.len());
    }
    if !plan.removed.is_empty() {
        debug!("`{name}`: {} previous channel(s) removed", plan.removed.len());
    }

    let render_deadline = hook_started.saturating_add(HOOK_BUDGET_SECS);
    let renderer = Renderer::new(settings, &lifecycle, tz, now);
    let emitted = emit_event_channels(
        &renderer,
        &plan,
        &inventories,
        previous.as_ref(),
        mode,
        MAX_CHANNELS,
        MAX_PROGRAMMES,
        render_deadline,
    );
    let mut channels = emitted.channels;
    let mut programmes = emitted.programmes;
    let stored = emitted.stored;
    let games = emitted.games;
    let capped = emitted.capped;
    if emitted.rendering_stopped > 0 {
        debug!("`{name}`: {} channel(s) are published without programmes this run", emitted.rendering_stopped);
    }
    if capped {
        warn!("`{name}`: the result hit the host limits ({MAX_CHANNELS} channels, {MAX_PROGRAMMES} programmes)");
    }

    // Team channels: one guide channel and its programmes per configured team, and
    // the managed channel of a team whose game is inside its window.
    let mut guide_channels: Vec<EpgChannel> = Vec::new();
    let configured = settings.teams();
    if !configured.is_empty() {
        let mut team_lists: BTreeMap<String, Vec<crate::model::Team>> = BTreeMap::new();
        for config in &configured {
            team_lists.entry(config.league.clone()).or_insert_with(|| {
                cache::load_teams(&config.league).unwrap_or_else(|| {
                    debug!("the team list of `{}` is not cached; team names cannot be resolved", config.league);
                    Vec::new()
                })
            });
        }
        let catalog = TeamCatalog::new(settings, team_lists);
        let (entries, omitted) = catalog.entries();
        let schedules = team::load_schedules(&entries);
        let team_plan = team::plan(&TeamPlanInput {
            settings,
            tz,
            now,
            entries: &entries,
            schedules: &schedules,
            games: &games,
            programme_budget: team::programme_budget(programmes.len()),
            channel_budget: MAX_CHANNELS.saturating_sub(channels.len()),
            programme_deadline_unix: render_deadline,
        });
        for line in omitted {
            warn!("`{name}`: {line}");
        }
        for line in &team_plan.reported {
            info!("`{name}`: {line}");
        }
        for line in &team_plan.omitted {
            warn!("`{name}`: {line}");
        }
        if team_plan.capped {
            warn!("`{name}`: a team guide hit a host limit");
        }
        guide_channels = team_plan.guide_channels;
        programmes.extend(team_plan.programmes);
        channels.extend(team_plan.channels);
    }

    let last_reset_unix =
        if plan.numbering.reset { Some(now) } else { previous.as_ref().and_then(|state| state.last_reset_unix) };
    let state = PlanState {
        kind: kind.to_string(),
        name: name.to_string(),
        updated_at: now,
        last_reset_unix,
        relayout_pending: false,
        channels: stored,
    };
    plans::store(&state)?;
    fingerprint::store_at(&numbering_key, &numbering_signature)?;
    registry::touch(&numbering_key, &state.binding())?;

    if settings.cache_logos() {
        let map = logos::LogoMap::load();
        for channel in &mut channels {
            logos::apply_channel(&map, channel);
        }
        for programme in &mut programmes {
            logos::apply_programme(&map, programme);
        }
        for guide in &mut guide_channels {
            logos::apply_guide_channel(&map, guide);
        }
    }

    Ok(ManagedChannelResult { channels, programmes, guide_channels })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lifecycle::{ChannelMember, ChannelNameInputs, LifecyclePlan},
        model::{Event, Status, StatusState, Team},
        numbering::NumberingOutcome,
    };
    use chrono_tz::Tz;
    use tuliprox_plugin_sdk::{mock, prelude::PluginSettings};

    const NOW: i64 = 1_795_953_600;

    fn inventory_stream(key: &str, input: &str) -> InventoryStream {
        InventoryStream {
            stream_key: key.to_string(),
            name: format!("stream {key}"),
            group: "Sports".to_string(),
            url: format!("https://provider.example/{key}.ts"),
            provider_stream_id: key.to_string(),
            input: input.to_string(),
            epg_id: String::new(),
            last_pass: 1,
            excluded: false,
        }
    }

    fn event() -> Event {
        Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            start_unix: NOW,
            home: Team { id: "12".to_string(), name: "Kansas City Chiefs".to_string(), ..Team::default() },
            away: Team { id: "8".to_string(), name: "Detroit Lions".to_string(), ..Team::default() },
            status: Status { state: StatusState::Live, ..Status::default() },
            ..Event::default()
        }
    }

    fn planned(id: &str, stream_key: &str, input: &str) -> PlannedChannel {
        PlannedChannel {
            id: id.to_string(),
            event_id: "evt-1".to_string(),
            segment: None,
            keyword: None,
            feed_side: None,
            feed_team_id: None,
            template: None,
            name_inputs: ChannelNameInputs {
                league: "nfl".to_string(),
                sport: "football".to_string(),
                ..ChannelNameInputs::default()
            },
            group: "Football | NFL".to_string(),
            number: Some(101),
            members: vec![ChannelMember {
                stream_key: stream_key.to_string(),
                stream_name: format!("stream {stream_key}"),
                input_name: input.to_string(),
                priority: 0,
                live_pinned: false,
            }],
            event: event(),
            create_at_unix: NOW - 60,
            end_at_unix: NOW + 3600,
            delete_at_unix: Some(NOW + 7200),
            live: true,
            live_pinned: None,
        }
    }

    #[test]
    fn a_changed_numbering_signature_arms_one_relayout() {
        let settings =
            Settings::parse(r#"{"leagues":["nfl"],"timezone":"UTC","numbering":{"stability":"gap","gap_size":5}}"#)
                .expect("the settings parse");
        let lifecycle = settings.lifecycle();
        let current = numbering::settings_fingerprint(&lifecycle.numbering);
        assert_eq!(lifecycle.numbering.gap_size, 5);

        assert!(!relayout_armed(None, &current, false), "a first run has nothing to re-grid");
        assert!(!relayout_armed(Some(&current), &current, true), "unchanged settings keep their numbers");
        assert!(relayout_armed(None, &current, true), "a stored plan with no recorded signature re-grids once");

        let changed = crate::numbering::NumberingSettings { gap_size: 7, ..lifecycle.numbering.clone() };
        let after = numbering::settings_fingerprint(&changed);
        assert_ne!(after, current);
        assert!(relayout_armed(Some(&current), &after, true), "a changed gap size re-grids on the next run");
    }

    #[test]
    fn a_member_missing_under_its_input_keeps_its_stored_previous_member() {
        let stream_for = |input: &str, key: &str| InventoryStream {
            stream_key: key.to_string(),
            name: format!("stream {key}"),
            group: "Sports".to_string(),
            url: format!("https://{}.example/{key}.ts", input.replace(' ', "-").to_ascii_lowercase()),
            provider_stream_id: key.to_string(),
            input: input.to_string(),
            epg_id: String::new(),
            last_pass: 1,
            excluded: false,
        };
        let mut inventories: BTreeMap<String, BTreeMap<String, InventoryStream>> = BTreeMap::new();
        inventories.entry("Provider A".to_string()).or_default().extend([
            ("10".to_string(), stream_for("Provider A", "10")),
            ("11".to_string(), stream_for("Provider A", "11")),
        ]);
        inventories
            .entry("Provider B".to_string())
            .or_default()
            .insert("10".to_string(), stream_for("Provider B", "10"));

        let mut channel = planned("channel-1", "10", "Provider A");
        for (input, key) in [("Provider B", "10"), ("Provider B", "11")] {
            channel.members.push(ChannelMember {
                stream_key: key.to_string(),
                stream_name: format!("stream {key}"),
                input_name: input.to_string(),
                priority: 1,
                live_pinned: false,
            });
        }
        let previous = PlanState {
            channels: vec![StoredChannel {
                id: "channel-1".to_string(),
                members: vec![
                    StoredMember {
                        stream_key: "10".to_string(),
                        input: "Provider A".to_string(),
                        url: "https://provider-a.example/10.ts".to_string(),
                        provider_stream_id: "10".to_string(),
                        ..StoredMember::default()
                    },
                    StoredMember {
                        stream_key: "11".to_string(),
                        input: "Provider B".to_string(),
                        url: "https://provider-b.example/11.ts".to_string(),
                        provider_stream_id: "11".to_string(),
                        ..StoredMember::default()
                    },
                ],
                ..StoredChannel::default()
            }],
            ..PlanState::default()
        };

        let members = resolve_members(&channel, &inventories, Some(&previous));
        let got: Vec<(&str, &str, &str)> = members
            .iter()
            .map(|member| (member.input.as_str(), member.stream_key.as_str(), member.url.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Provider A", "10", "https://provider-a.example/10.ts"),
                ("Provider B", "10", "https://provider-b.example/10.ts"),
                ("Provider B", "11", "https://provider-b.example/11.ts"),
            ],
            "a member keeps its own input, and a same-key stream of another input never replaces it"
        );
    }

    #[test]
    fn the_hook_stops_rendering_programmes_once_its_budget_is_spent() {
        mock::reset();
        mock::set_now(NOW);
        let settings = Settings::parse(r#"{"leagues":["nfl"],"timezone":"UTC"}"#).expect("the settings parse");
        let lifecycle = settings.lifecycle();
        let renderer = Renderer::new(&settings, &lifecycle, Tz::UTC, NOW);
        let mut inventories: BTreeMap<String, BTreeMap<String, InventoryStream>> = BTreeMap::new();
        inventories
            .entry("Provider A".to_string())
            .or_default()
            .insert("10".to_string(), inventory_stream("10", "Provider A"));
        let plan = LifecyclePlan {
            channels: vec![planned("channel-1", "10", "Provider A"), planned("channel-2", "10", "Provider A")],
            dropped: Vec::new(),
            removed: Vec::new(),
            numbering: NumberingOutcome::default(),
        };

        // The hook has spent its whole budget before the first programme.
        let emitted =
            emit_event_channels(&renderer, &plan, &inventories, None, FallbackStreams::BestOnly, 10_000, 10_000, NOW);
        assert_eq!(emitted.channels.len(), 2, "channels are still emitted");
        assert!(emitted.programmes.is_empty(), "no programme is rendered past the budget");
        assert_eq!(emitted.rendering_stopped, 2, "both channels lost their programmes");
        let warnings = mock::logs().into_iter().filter(|line| line.message.contains("time budget")).collect::<Vec<_>>();
        assert_eq!(warnings.len(), 1, "one warning, not one per channel");
        assert!(warnings[0].message.contains('2'), "the warning names the count: {}", warnings[0].message);

        // A deadline in the future renders as before.
        mock::reset();
        mock::set_now(NOW);
        let emitted = emit_event_channels(
            &renderer,
            &plan,
            &inventories,
            None,
            FallbackStreams::BestOnly,
            10_000,
            10_000,
            NOW + HOOK_BUDGET_SECS,
        );
        assert_eq!(emitted.rendering_stopped, 0);
        assert!(!emitted.programmes.is_empty(), "the programmes are rendered inside the budget");
    }

    #[test]
    fn the_channel_cap_stops_the_emission_but_every_channel_keeps_its_plan_entry() {
        let settings = Settings::parse(r#"{"leagues":["nfl"],"timezone":"UTC"}"#).expect("the settings parse");
        let lifecycle = settings.lifecycle();
        let renderer = Renderer::new(&settings, &lifecycle, Tz::UTC, NOW);
        let mut inventories: BTreeMap<String, BTreeMap<String, InventoryStream>> = BTreeMap::new();
        inventories
            .entry("Provider A".to_string())
            .or_default()
            .insert("10".to_string(), inventory_stream("10", "Provider A"));
        let plan = LifecyclePlan {
            channels: vec![planned("channel-1", "10", "Provider A"), planned("channel-2", "10", "Provider A")],
            dropped: Vec::new(),
            removed: Vec::new(),
            numbering: NumberingOutcome::default(),
        };

        let emitted = emit_event_channels(
            &renderer,
            &plan,
            &inventories,
            None,
            FallbackStreams::BestOnly,
            1,
            10_000,
            NOW + HOOK_BUDGET_SECS,
        );
        assert_eq!(emitted.channels.len(), 1, "only one channel fits the cap");
        assert_eq!(emitted.channels[0].id, "channel-1");
        assert_eq!(emitted.stored.len(), 2, "both channels keep their plan entry");
        assert_eq!(emitted.stored[1].id, "channel-2");
        assert!(emitted.capped);
        assert_eq!(emitted.games.len(), 1, "both channels share one event");
        assert_eq!(emitted.games["evt-1"].len(), 1);
    }
}
