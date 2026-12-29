//! The hook bodies and the shared work they do.
//!
//! [`loaded`] merges the batches of a configured source into its inventory and
//! matches their streams;
//! [`reconcile`] plans, numbers, renders and returns the managed channels;
//! [`update`] decides whether a cache refresh changed a lifecycle window.
//!
//! Everything here reads the KV store and the host clock only. Nothing calls
//! the network: the refresh task owns the ESPN requests.

pub mod follow_up;
pub mod guide_titles;
pub mod loaded;
pub mod reconcile;
pub mod update;

use crate::{
    cache,
    filler::event::{EventFillerConfig, EventFillerGenerator, EventFillerInput, EventFillerOptions},
    lifecycle::{
        identity::FeedSide,
        timing::{match_days, segment_start_unix},
        FeedLabelStyle, PlannedChannel,
    },
    matching::classifier::FeedSide as ClassifierFeedSide,
    model::{Event, StatusState, Team},
    settings::PluginTemplates,
    templates::{
        conditions::ConditionSelector,
        context::{GameContext, RenderSettings, TeamChannelContext, TemplateContext},
        model::Template,
        resolver::TemplateResolver,
        variables::home_away,
    },
    time, Settings,
};
use chrono_tz::Tz;
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

/// The most streams one input's merged inventory keeps.
pub const MAX_INVENTORY_STREAMS: usize = 20_000;
/// The most streams one `playlist.loaded` call matches; the rest wait for the
/// next pass, so a huge playlist cannot overrun the hook deadline.
pub const MAX_MATCH_STREAMS: usize = 4_000;
/// Seconds of matching one `playlist.loaded` call may spend. The inventory scan
/// gets [`INVENTORY_BUDGET_SECS`] — up to one second more on the host clock, which
/// counts whole seconds and stops the scan only after the budget is exceeded —
/// and the KV writes get the rest of the host's five-second hook deadline.
pub const MATCH_BUDGET_SECS: i64 = 3;
/// Seconds of whole host clock the inventory scan of one `playlist.loaded` call
/// may spend. The scan stops once more than this many seconds have passed, so it
/// can use up to one second more; the rest of the deadline belongs to matching
/// and the KV writes.
pub const INVENTORY_BUDGET_SECS: i64 = 1;
/// The host caps one binding at 10,000 managed channels.
pub const MAX_CHANNELS: usize = 10_000;
/// The host caps one binding at 200,000 programmes.
pub const MAX_PROGRAMMES: usize = 200_000;

/// The leagues a source searches: its own list, else the configured leagues.
pub(crate) fn source_leagues(source: Option<&crate::settings::SourceSettings>, settings: &Settings) -> Vec<String> {
    match source {
        Some(source) if !source.leagues.is_empty() => source.leagues.clone(),
        _ => settings.league_codes(),
    }
}

pub(crate) fn lifecycle_side(side: Option<ClassifierFeedSide>) -> Option<FeedSide> {
    side.map(|side| match side {
        ClassifierFeedSide::Home => FeedSide::Home,
        ClassifierFeedSide::Away => FeedSide::Away,
    })
}

/// The local day keys the pipeline reads: `today-1 ..= today+days_ahead`, plus
/// one day beyond each end.
///
/// ESPN buckets a scoreboard day in US Eastern, so a game just after the user's
/// midnight sits in the neighbouring bucket. The extra ends put it in the pool
/// before a failure is remembered, and the refresh task fetches exactly these
/// days.
#[must_use]
pub fn window_days(settings: &Settings, tz: &Tz, now: i64) -> Vec<i64> {
    let Some(today) = time::local_date(tz, now) else { return Vec::new() };
    let days = i64::from(settings.days_ahead());
    let mut keys = Vec::with_capacity((days + 4) as usize);
    for offset in -2..=days.saturating_add(1) {
        if let Some(day) = cache::day_key_offset(today, offset) {
            keys.push(day);
        }
    }
    keys
}

/// Every cached event of `leagues` inside the window, by event id, with whether
/// every `(league, day)` pair of the window loaded completely.
///
/// The same event can be listed on two cached days (a flexed kickoff, a
/// multi-day tournament). The freshest copy wins: newest fetch first, then the
/// later day, so a stale bucket cannot overwrite a refreshed one.
///
/// The flag is false when a day is absent, or when its index exists but a part
/// of its value is missing: a failure was then produced against an incomplete
/// pool and must not be remembered. The events and the flag come from one pass
/// over the days.
#[must_use]
pub fn cached_pool(settings: &Settings, leagues: &[String], tz: &Tz, now: i64) -> (BTreeMap<String, Event>, bool) {
    let days = window_days(settings, tz, now);
    let mut freshest: Freshest<Event> = BTreeMap::new();
    let mut complete = true;
    for league in leagues {
        for (offset, day) in days.iter().enumerate() {
            let Some((cached, meta)) = cache::load_with_meta(league, *day) else {
                complete = false;
                continue;
            };
            let rank = (meta.fetched_at.unwrap_or(i64::MIN), offset);
            for event in cached {
                keep_freshest(&mut freshest, event.id.clone(), rank, event);
            }
        }
    }
    (freshest.into_iter().map(|(id, (event, _))| (id, event)).collect(), complete)
}

/// Kept copies by event id, each with the `(fetched_at, day offset)` rank it won with.
pub type Freshest<V> = BTreeMap<String, (V, (i64, usize))>;

/// Keeps `value` for `id` when its `(fetched_at, day offset)` rank beats the copy
/// already kept: the newest fetch wins, then the later day. The one rule every
/// reader of several cached days applies to an event listed on more than one.
pub fn keep_freshest<V>(kept: &mut Freshest<V>, id: String, rank: (i64, usize), value: V) {
    match kept.get(&id) {
        Some((_, best)) if *best >= rank => {}
        _ => {
            kept.insert(id, (value, rank));
        }
    }
}

/// Every cached event of `leagues` inside the window, by event id. See
/// [`cached_pool`] for the merge order; use it when the completeness of the
/// window matters too.
#[must_use]
pub fn cached_events(settings: &Settings, leagues: &[String], tz: &Tz, now: i64) -> BTreeMap<String, Event> {
    cached_pool(settings, leagues, tz, now).0
}

/// Feed badge detection version. Bump it when a badge pattern changes, so
/// verdicts remembered under the old patterns are scored again.
const FEED_DETECTION_VERSION: u32 = 2;

/// A fingerprint of the settings that shape matching: the tracked leagues, the
/// source filters, the day window, the timezone and the feed terms. A change
/// clears the remembered failures at the next loaded run.
#[must_use]
pub fn settings_fingerprint(settings: &Settings) -> String {
    let leagues = serde_json::to_string(&settings.leagues).unwrap_or_default();
    let sources = serde_json::to_string(&settings.sources).unwrap_or_default();
    let teams = serde_json::to_string(&settings.teams).unwrap_or_default();
    let feed = settings.lifecycle();
    let home_terms = serde_json::to_string(&feed.feed_separation.home_terms).unwrap_or_default();
    let away_terms = serde_json::to_string(&feed.feed_separation.away_terms).unwrap_or_default();
    let text = format!(
        "{}|{}|{}|{}|{}|feed{}|{}|{}",
        leagues,
        sources,
        teams,
        settings.days_ahead(),
        settings.timezone.trim(),
        FEED_DETECTION_VERSION,
        home_terms,
        away_terms
    );
    crate::state::digest(&text)
}

/// A fingerprint of the configured feed badge terms alone, with the detection
/// version. A change clears the successful match verdicts, which were scored
/// against badges the old terms read differently.
#[must_use]
pub fn feed_terms_fingerprint(settings: &Settings) -> String {
    let feed = settings.lifecycle();
    let home_terms = serde_json::to_string(&feed.feed_separation.home_terms).unwrap_or_default();
    let away_terms = serde_json::to_string(&feed.feed_separation.away_terms).unwrap_or_default();
    let feed_team_sources: Vec<(String, Option<String>)> = settings
        .sources()
        .iter()
        .map(|source| (source.input.clone(), source.custom_regex.feed_team_source().map(str::to_string)))
        .collect();
    let feed_team = serde_json::to_string(&feed_team_sources).unwrap_or_default();
    crate::state::digest(&format!("feed{FEED_DETECTION_VERSION}|{home_terms}|{away_terms}|{feed_team}"))
}

/// The team identity index of the events in hand: every cached team with the
/// league it plays in, which lets the matcher veto impossible fixtures before
/// string scoring. No separate team list is cached, so the event pool is the
/// team source.
#[must_use]
pub fn team_index(
    events: &BTreeMap<String, Event>,
    leagues: &[String],
) -> crate::matching::identity::TeamIdentityIndex {
    let mut rows = Vec::new();
    let mut seen: BTreeSet<(String, String, String, String, String)> = BTreeSet::new();
    for event in events.values() {
        for team in [&event.home, &event.away] {
            if team.name.trim().is_empty() || team.id.starts_with('-') || team.name.trim().eq_ignore_ascii_case("tbd") {
                continue;
            }
            let league = if team.league.is_empty() { event.league.clone() } else { team.league.clone() };
            let sport = if team.sport.is_empty() { event.sport.clone() } else { team.sport.clone() };
            let key =
                (team.name.clone(), team.short_name.clone(), team.abbreviation.clone(), league.clone(), sport.clone());
            if seen.insert(key.clone()) {
                rows.push(crate::matching::identity::TeamRow {
                    name: key.0,
                    short_name: (!key.1.is_empty()).then_some(key.1),
                    abbreviation: (!key.2.is_empty()).then_some(key.2),
                    league,
                    sport,
                });
            }
        }
    }
    let mut labels: Vec<String> = leagues.to_vec();
    for code in leagues {
        if let Some(league) = crate::leagues::get(code) {
            labels.push(league.display().to_string());
            if let Some(alias) = league.league_alias.as_deref().filter(|alias| !alias.is_empty()) {
                labels.push(alias.to_string());
            }
        }
    }
    crate::matching::identity::TeamIdentityIndex::new(&rows, &labels)
}

/// A cached-event map grouped for the matcher's candidate pool.
#[must_use]
pub fn by_league(events: &BTreeMap<String, Event>) -> BTreeMap<String, Vec<Event>> {
    let mut grouped: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for event in events.values() {
        grouped.entry(event.league.clone()).or_default().push(event.clone());
    }
    for list in grouped.values_mut() {
        list.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
    }
    grouped
}

/// A blank template, for a configuration whose catalog holds no event template
/// at all: every format resolves empty and the renderer falls back to the
/// event's own text.
fn empty_template() -> &'static Template {
    static DEFAULT: std::sync::OnceLock<Template> = std::sync::OnceLock::new();
    DEFAULT.get_or_init(|| {
        Template::default_named(crate::settings::DEFAULT_EVENT_TEMPLATE)
            .or_else(|| Template::defaults().first())
            .cloned()
            .unwrap_or_default()
    })
}

/// A plan number as the host channel number, when it fits.
#[must_use]
pub fn channel_number(number: Option<i64>) -> Option<u32> {
    number.and_then(|number| u32::try_from(number).ok()).filter(|number| *number > 0)
}

/// The render context of one event from one side: the home side when `home`,
/// the away side otherwise, with the card segment or racing session the channel
/// carries. An event channel renders with this, and so does the logo candidate
/// pass that runs before a channel exists.
///
/// A segment channel is anchored to its own segment's start: the event start is
/// replaced by [`segment_start_unix`] when the segment names one, so every
/// reader of the context (name, art, conditions) agrees on the channel's time.
#[must_use]
pub fn event_context(event: &Event, home: bool, card_segment: Option<&str>) -> (TemplateContext, GameContext) {
    let mut anchored = event.clone();
    if let Some(start) = segment_start_unix(&anchored, card_segment) {
        anchored.start_unix = start;
    }
    let team = if home { anchored.home.clone() } else { anchored.away.clone() };
    let opponent = if home { anchored.away.clone() } else { anchored.home.clone() };
    let league = anchored.league.clone();
    let sport = anchored.sport.clone();
    let game = GameContext {
        event: Some(anchored),
        is_home: home,
        team: Some(team.clone()),
        opponent: Some(opponent),
        opponent_stats: None,
        odds: None,
        card_segment: card_segment.map(str::to_string),
    };
    let team_config = TeamChannelContext {
        team_id: team.id.clone(),
        league,
        sport,
        team_name: team.name.clone(),
        team_abbrev: Some(team.abbreviation.clone()),
        team_short_name: Some(team.short_name.clone()),
        team_logo_url: team.logo_url.clone(),
        ..TeamChannelContext::default()
    };
    let context = TemplateContext {
        game_context: Some(game.clone()),
        team_config,
        team: Some(team),
        ..TemplateContext::default()
    };
    (context, game)
}

/// The same context with the cached record, rank and streak statistics of both
/// sides filled in. The hooks read the KV cache; nothing here calls the provider.
#[must_use]
pub fn event_context_with_stats(
    event: &Event,
    home: bool,
    card_segment: Option<&str>,
) -> (TemplateContext, GameContext) {
    let (mut context, mut game) = event_context(event, home, card_segment);
    context.team_stats = game.team.as_ref().and_then(|team| crate::stats::event_team_stats(event, team));
    if let Some(opponent) = game.opponent.as_ref() {
        game.opponent_stats = crate::stats::event_team_stats(event, opponent);
    }
    context.game_context = Some(game.clone());
    (context, game)
}

fn has_feed_placeholder(format: &str) -> bool {
    let lowered = format.to_ascii_lowercase();
    ["{feed_", "{is_home_feed", "{is_away_feed", "{broadcast_feed"].iter().any(|prefix| lowered.contains(prefix))
}

/// Renders the names, logos and programmes of planned channels through the
/// configured templates.
pub struct Renderer {
    templates: PluginTemplates,
    render: RenderSettings,
    timing: crate::lifecycle::TimingSettings,
    filler: crate::settings::FillerSettings,
    feed_label_style: FeedLabelStyle,
    tz: Tz,
    now: i64,
}

impl Renderer {
    /// A renderer for one reconcile run.
    #[must_use]
    pub fn new(settings: &Settings, lifecycle: &crate::lifecycle::LifecycleSettings, tz: Tz, now: i64) -> Self {
        let templates = settings.templates();
        let render = templates.render.settings(tz, now);
        Self {
            templates,
            render,
            timing: lifecycle.timing.clone(),
            filler: settings.filler(),
            feed_label_style: lifecycle.feed_separation.label_style,
            tz,
            now,
        }
    }

    fn resolver(&self) -> TemplateResolver { TemplateResolver::new(self.render.clone()) }

    /// The template that owns `channel`: its selection, else the fallback, else
    /// an empty template whose blank formats fall back to the event data.
    fn template_for(&self, channel: &PlannedChannel) -> &Template {
        if let Some(selection) = channel.template.as_ref() {
            if let Some(template) = self.templates.template(&selection.selection.template) {
                return template;
            }
        }
        if let Some(template) = self.templates.event_template(&channel.event.sport, &channel.event.league) {
            return template;
        }
        empty_template()
    }

    fn feed_team(channel: &PlannedChannel) -> Option<&Team> {
        let id = channel.feed_team_id.as_deref()?;
        let event = &channel.event;
        if id == event.home.id {
            Some(&event.home)
        } else if id == event.away.id {
            Some(&event.away)
        } else {
            None
        }
    }

    fn context(&self, channel: &PlannedChannel) -> (TemplateContext, GameContext) {
        let event = &channel.event;
        let home = channel.feed_side != Some(FeedSide::Away);
        let (mut context, game) = event_context_with_stats(event, home, channel.segment.as_deref());
        context.feed_team = Self::feed_team(channel).cloned();
        context.extra_vars.insert("exception_keyword".to_string(), channel.name_inputs.keyword_display.clone());
        (context, game)
    }

    /// The rendered channel name.
    #[must_use]
    pub fn channel_name(&self, channel: &PlannedChannel) -> String {
        let template = self.template_for(channel);
        let (context, game) = self.context(channel);
        let format = template
            .event_channel_name
            .as_deref()
            .filter(|format| !format.trim().is_empty())
            .unwrap_or(&template.title_format);
        let resolved = self.resolver().resolve(format, &context);
        let name = if !resolved.trim().is_empty() {
            resolved
        } else if !channel.event.name.trim().is_empty() {
            channel.event.name.clone()
        } else {
            channel.id.clone()
        };
        if context.feed_team.is_some() && !has_feed_placeholder(format) {
            let label = home_away::feed_label(&context, Some(&game), &self.render, self.feed_label_style);
            if !label.is_empty() {
                return format!("{name} ({label})");
            }
        }
        name
    }

    /// The rendered channel logo, when the template carries one.
    ///
    /// When the template's logo resolves to nothing - a relative starter
    /// path with an empty `art_base_url` - the channel falls back to a
    /// provider team or league logo instead of emitting a host-less path.
    #[must_use]
    pub fn channel_logo(&self, channel: &PlannedChannel) -> Option<String> {
        let template = self.template_for(channel);
        if let Some(art) = template.event_channel_logo_url.as_deref().filter(|art| !art.trim().is_empty()) {
            let (context, _) = self.context(channel);
            let logo = self.resolver().resolve_art(art, &context);
            if !logo.trim().is_empty() {
                return Some(logo);
            }
        }
        self.fallback_channel_logo(channel)
    }

    /// The first provider logo of `channel`, normalized through the art base
    /// URL: the feed team's, then the home and away teams', then the league's.
    /// A relative URL with an empty `art_base_url` yields nothing and is
    /// skipped.
    fn fallback_channel_logo(&self, channel: &PlannedChannel) -> Option<String> {
        let base = &self.render.art_base_url;
        let normalize = |url: &str| {
            let logo = crate::templates::resolver::apply_art_base_url(url, base);
            (!logo.trim().is_empty()).then_some(logo)
        };
        [
            Self::feed_team(channel).and_then(|team| team.logo_url.as_deref()),
            channel.event.home.logo_url.as_deref(),
            channel.event.away.logo_url.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(normalize)
        .or_else(|| {
            let league_logo = crate::templates::league_info::league_logo(&channel.event.league);
            normalize(&league_logo)
        })
    }

    /// The event programme and the filler around it, keyed by `channel_id`.
    #[must_use]
    pub fn programmes(&self, channel: &PlannedChannel, channel_id: &str) -> Vec<EpgProgrammeV11> {
        let template = self.template_for(channel);
        let start = segment_start_unix(&channel.event, channel.segment.as_deref()).unwrap_or(channel.event.start_unix);
        let stop = channel.end_at_unix;
        // A channel with no room has no programme at all: filler without the event
        // it surrounds would leave a pregame and a postgame around nothing.
        if stop <= start {
            return Vec::new();
        }
        let create = channel.create_at_unix;
        let delete = channel.delete_at_unix.unwrap_or(stop).max(stop);

        let days = if channel.segment.is_none() { match_days(&channel.event) } else { Vec::new() };
        let Some(last_day) = days.last() else {
            let mut programmes = vec![self.event_programme(channel, template, channel_id, start, stop, false)];
            programmes.extend(self.filler(channel, template, channel_id, (start, stop), (create, delete)));
            return programmes;
        };

        // One programme per day of play. The time between two days is pregame of
        // the next day; the postgame follows the last day only. The lifecycle set
        // the end of the last day, so its length, a custom one too, is that of every day.
        let day_length = stop.saturating_sub(last_day.start_unix);
        if day_length <= 0 {
            return Vec::new();
        }
        let mut programmes = Vec::new();
        let mut free_from = create;
        for (index, day) in days.iter().enumerate() {
            let next = days.get(index + 1).map(|next| next.start_unix);
            let day_stop = next.map_or(stop, |next| day.start_unix.saturating_add(day_length).min(next));
            if day_stop <= day.start_unix {
                continue;
            }
            let mut anchored = channel.clone();
            anchored.event.start_unix = day.start_unix;
            let free_to = if next.is_some() { day_stop } else { delete };
            programmes.push(self.event_programme(&anchored, template, channel_id, day.start_unix, day_stop, true));
            programmes.extend(self.filler(
                &anchored,
                template,
                channel_id,
                (day.start_unix, day_stop),
                (free_from, free_to),
            ));
            free_from = free_from.max(day_stop);
        }
        programmes
    }

    /// The programme of the event itself, or of one day of it.
    fn event_programme(
        &self,
        channel: &PlannedChannel,
        template: &Template,
        channel_id: &str,
        start: i64,
        stop: i64,
        is_multi_day: bool,
    ) -> EpgProgrammeV11 {
        let (context, game) = self.context(channel);
        let resolver = self.resolver();
        let selection =
            ConditionSelector::new().select_fields(&template.conditional_descriptions, Some(&context), Some(&game));
        let pick = |field: &str, fallback: &str| -> String {
            selection
                .fields
                .get(field)
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| fallback.to_string())
        };
        let title = resolver.resolve(&pick("title", &template.title_format), &context);
        let subtitle = resolver.resolve(&pick("subtitle", &template.subtitle_template), &context);
        let description =
            selection.fields.get("description").map(|text| resolver.resolve(text, &context)).unwrap_or_default();
        let art =
            selection.fields.get("program_art_url").map_or_else(|| template.art().to_string(), |text| text.clone());
        let icon = (!art.trim().is_empty())
            .then(|| resolver.resolve_art(&art, &context))
            .filter(|icon| !icon.trim().is_empty());
        let categories = self.categories(template, &resolver, &context);
        // Between two days of play the match is live, but no day is on.
        let is_on = !is_multi_day || (start..stop).contains(&self.now);
        EpgProgrammeV11 {
            channel: channel_id.to_string(),
            start,
            stop,
            title: (!title.trim().is_empty()).then_some(title),
            description: (!description.trim().is_empty()).then_some(description),
            categories,
            catchup_id: None,
            icon,
            is_live: template.xmltv_flags.live && is_on && channel.event.status.state == StatusState::Live,
            is_new: template.xmltv_flags.new,
            previously_shown: false,
            extra: Vec::new(),
            sub_title: (!subtitle.trim().is_empty()).then_some(subtitle),
            episode_nums: Vec::new(),
        }
    }

    fn categories(
        &self,
        template: &Template,
        resolver: &TemplateResolver,
        context: &TemplateContext,
    ) -> Vec<EpgCategory> {
        template
            .xmltv_categories
            .iter()
            .map(|category| resolver.resolve(category, context))
            .filter(|category| !category.trim().is_empty())
            .map(|category| EpgCategory { value: category, lang: None })
            .collect()
    }

    /// The filler around `event`, a start and an end, inside `window`.
    fn filler(
        &self,
        channel: &PlannedChannel,
        template: &Template,
        channel_id: &str,
        (event_start, event_end): (i64, i64),
        (window_start, window_end): (i64, i64),
    ) -> Vec<EpgProgrammeV11> {
        if !self.filler.pregame_enabled && !self.filler.postgame_enabled {
            return Vec::new();
        }
        let base = EventFillerConfig::from_template(template);
        let config = EventFillerConfig {
            pregame_enabled: self.filler.pregame_enabled && base.pregame_enabled,
            postgame_enabled: self.filler.postgame_enabled && base.postgame_enabled,
            ..base
        };
        let pregame_start = if self.filler.pregame_minutes > 0 {
            window_start.max(event_start.saturating_sub(self.filler.pregame_minutes.saturating_mul(60)))
        } else {
            window_start
        };
        let postgame_end = if self.filler.postgame_minutes > 0 {
            window_end.min(event_end.saturating_add(self.filler.postgame_minutes.saturating_mul(60))).max(event_end)
        } else {
            window_end
        };
        let options = EventFillerOptions {
            epg_start_unix: Some(pregame_start),
            epg_end_unix: Some(postgame_end),
            epg_timezone: self.tz.name().to_string(),
            sport_durations: self.timing.sport_durations.clone(),
            default_duration: self.timing.default_duration_hours,
            postgame_buffer_hours: 0.0,
            event_end_override_unix: Some(event_end),
            prepend_postponed_label: true,
            now_unix: self.now,
            art_base_url: self.render.art_base_url.clone(),
            matchup_order: self.render.matchup_order,
            time_format_24h: self.render.time_format_24h,
            show_timezone: self.render.show_timezone,
        };
        let home_stats = crate::stats::event_team_stats(&channel.event, &channel.event.home);
        let away_stats = crate::stats::event_team_stats(&channel.event, &channel.event.away);
        let input = EventFillerInput {
            home_stats: home_stats.as_ref(),
            away_stats: away_stats.as_ref(),
            odds: None,
            card_segment: channel.segment.as_deref(),
            exception_keyword: Some(channel.name_inputs.keyword_display.as_str()),
        };
        // A segment channel anchors its filler to the segment's start, as its
        // event context does: the event's own start can be days earlier.
        let mut anchored = channel.event.clone();
        anchored.start_unix = event_start;
        EventFillerGenerator::new(config, options)
            .generate(&anchored, channel_id, input)
            .into_iter()
            .map(|programme| EpgProgrammeV11 {
                channel: programme.channel_id,
                start: programme.start,
                stop: programme.stop,
                title: (!programme.title.trim().is_empty()).then_some(programme.title),
                description: programme.description,
                categories: programme.categories.into_iter().map(|value| EpgCategory { value, lang: None }).collect(),
                catchup_id: None,
                icon: programme.icon,
                is_live: programme.is_live,
                is_new: programme.is_new,
                previously_shown: false,
                extra: Vec::new(),
                sub_title: programme.subtitle,
                episode_nums: Vec::new(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::{
        cache,
        model::{Event, Status, StatusState, Team},
    };
    use tuliprox_plugin_sdk::mock;

    /// 2026-11-29T12:00Z, a Sunday.
    const NOW: i64 = 1_795_953_600;

    fn settings(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

    fn event(id: &str, start_unix: i64) -> Event {
        Event {
            id: id.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            start_unix,
            home: Team { id: "12".to_string(), name: "Kansas City Chiefs".to_string(), ..Team::default() },
            away: Team { id: "8".to_string(), name: "Detroit Lions".to_string(), ..Team::default() },
            status: Status { state: StatusState::Scheduled, ..Status::default() },
            ..Event::default()
        }
    }

    #[test]
    fn the_window_reaches_one_day_past_each_end() {
        mock::reset();
        mock::set_now(NOW);
        // Tokyo is nine hours ahead: 21:00 on the 29th.
        let settings = settings(r#"{"leagues":["nfl"],"days_ahead":2,"timezone":"Asia/Tokyo"}"#);
        let tz = settings.timezone_or_utc();
        assert_eq!(window_days(&settings, &tz, NOW), [20261127, 20261128, 20261129, 20261130, 20261201, 20261202]);
    }

    #[test]
    fn a_border_event_is_in_the_pool_and_a_missing_border_bucket_leaves_it_incomplete() {
        mock::reset();
        mock::set_now(NOW);
        // Los Angeles is eight hours behind: 04:00 on the 29th.
        let settings = settings(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"America/Los_Angeles"}"#);
        let tz = settings.timezone_or_utc();
        let days = window_days(&settings, &tz, NOW);
        assert_eq!(days, [20261127, 20261128, 20261129, 20261130, 20261201]);
        let leagues = ["nfl".to_string()];

        for day in &days[1..] {
            cache::store("nfl", *day, &[], cache::TTL_SCHEDULE_SECS).expect("the day is cached");
        }
        assert!(!cached_pool(&settings, &leagues, &tz, NOW).1, "the leading border bucket is missing");

        cache::store("nfl", days[0], &[event("border", NOW - 40 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the day is cached");
        assert!(cached_pool(&settings, &leagues, &tz, NOW).1, "every bucket of the window is cached");
        assert!(
            cached_events(&settings, &leagues, &tz, NOW).contains_key("border"),
            "an event only the border bucket lists is in the pool"
        );
    }

    #[test]
    fn a_bucket_whose_parts_are_missing_leaves_the_window_incomplete() {
        mock::reset();
        mock::set_now(NOW);
        let settings = settings(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"UTC"}"#);
        let tz = settings.timezone_or_utc();
        let days = window_days(&settings, &tz, NOW);
        let leagues = ["nfl".to_string()];
        let padding = "x".repeat(600);
        let many: Vec<Event> = (0..2_000)
            .map(|index| {
                let mut event = event(&format!("e{index}"), NOW + index);
                event.name = padding.clone();
                event
            })
            .collect();
        for day in &days {
            cache::store("nfl", *day, &[], cache::TTL_SCHEDULE_SECS).expect("the day is cached");
        }
        assert!(cached_pool(&settings, &leagues, &tz, NOW).1);
        cache::store("nfl", days[2], &many, cache::TTL_SCHEDULE_SECS).expect("the day is cached");

        // The quota killed the store after the index: one part is missing.
        let snapshot = tuliprox_plugin_sdk::mock::kv_snapshot();
        let key = cache::key("nfl", days[2]);
        let lost = snapshot
            .keys()
            .find(|candidate| candidate.starts_with(&format!("{key}:")) && candidate.ends_with(":1"))
            .cloned()
            .expect("the split day has a second part");
        tuliprox_plugin_sdk::kv::delete(&lost).expect("the mock store deletes");
        assert!(!cached_pool(&settings, &leagues, &tz, NOW).1, "a day that lost a part is not covered");
    }

    #[test]
    fn the_trailing_border_bucket_is_required_too() {
        mock::reset();
        mock::set_now(NOW);
        let settings = settings(r#"{"leagues":["nfl"],"days_ahead":1,"timezone":"Asia/Tokyo"}"#);
        let tz = settings.timezone_or_utc();
        let days = window_days(&settings, &tz, NOW);
        let leagues = ["nfl".to_string()];
        for day in &days[..days.len() - 1] {
            cache::store("nfl", *day, &[], cache::TTL_SCHEDULE_SECS).expect("the day is cached");
        }
        assert!(!cached_pool(&settings, &leagues, &tz, NOW).1, "the trailing border bucket is missing");
    }

    #[test]
    fn cached_pool_keeps_espn_and_openligadb_events_with_matching_numeric_ids() {
        mock::reset();
        mock::set_now(NOW);
        let settings = settings(r#"{"leagues":["nfl","ger.3"],"days_ahead":1,"timezone":"UTC"}"#);
        let tz = settings.timezone_or_utc();
        let days = window_days(&settings, &tz, NOW);
        for league in ["nfl", "ger.3"] {
            for day in &days {
                cache::store(league, *day, &[], cache::TTL_SCHEDULE_SECS).expect("day caches");
            }
        }
        let espn_event = event("84745", NOW + 3600);
        let oldb_payload = serde_json::json!([{
            "matchID": 84745,
            "matchDateTimeUTC": "2026-11-29T18:30:00Z",
            "matchIsFinished": false,
            "team1": { "teamId": 553, "teamName": "SV Waldhof Mannheim", "shortName": "Mannheim" },
            "team2": { "teamId": 185, "teamName": "Fortuna Düsseldorf", "shortName": "Düsseldorf" },
            "matchResults": []
        }]);
        let oldb_events = crate::providers::openligadb::parse::events(&oldb_payload, "ger.3", "soccer", NOW);
        cache::store("nfl", 20261129, &[espn_event], cache::TTL_SCHEDULE_SECS).expect("espn day caches");
        cache::store("ger.3", 20261129, &oldb_events, cache::TTL_SCHEDULE_SECS).expect("oldb day caches");

        let leagues = ["nfl".to_string(), "ger.3".to_string()];
        let (pool, complete) = cached_pool(&settings, &leagues, &tz, NOW);
        assert!(complete);
        let ids: Vec<&str> = pool.keys().map(String::as_str).collect();
        assert_eq!(ids, ["84745", "oldb-84745"]);
    }
}
