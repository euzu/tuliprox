//! Logo URLs through the host image cache.
//!
//! Every logo the plugin emits — the managed channel logo, the guide channel
//! icon, the programme art and the league and team logos a template resolves —
//! is a URL the server can serve from its resource cache. The
//! `refresh-schedules` task fetches each candidate through `cache-image` and
//! stores the mapping from the upstream URL to the locally served one in KV;
//! the reconcile hook only reads that mapping.
//!
//! A URL the mapping does not hold stays the upstream URL, and a failed fetch
//! keeps it too: a logo is decoration, never a reason to drop a channel.

use crate::{
    cache,
    model::{Event, Team},
    pipeline,
    settings::PluginTemplates,
    team::{self, TeamCatalog},
    templates::{
        context::RenderSettings,
        league_info,
        model::Template,
        resolver::{apply_art_base_url, TemplateResolver},
    },
    Settings,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::prelude::*;

/// The KV key of the upstream-to-cached map.
pub const MAP_KEY: &str = "logos/map";
/// The most bytes the stored map may take. The value composes of the URLs
/// themselves, so this bounds the KV value well below the host's 1 MiB limit.
pub const MAX_MAP_BYTES: usize = 512 * 1024;
/// The longest URL the map holds; longer ones are not fetched.
pub const MAX_URL_BYTES: usize = 512;
/// The most URLs one refresh caches; the rest wait for the next run.
pub const MAX_CANDIDATES: usize = 4_000;
/// Seconds the logo pass may spend fetching; the rest of the task deadline is
/// left for the schedules and the report.
pub const FETCH_BUDGET_SECS: i64 = 45;

/// The upstream URL to cached URL mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoMap {
    #[serde(default)]
    entries: BTreeMap<String, String>,
}

impl LogoMap {
    /// A map from `(upstream, cached)` pairs; a later pair wins.
    #[must_use]
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self { entries: pairs.into_iter().collect() }
    }

    /// The stored map. A read error reads as an empty map: the run then emits
    /// the upstream URLs.
    #[must_use]
    pub fn load() -> Self {
        match kv::get_json::<Self>(MAP_KEY) {
            Ok(Some(map)) => map,
            Ok(None) => Self::default(),
            Err(err) => {
                debug!("the logo map is unreadable, using the upstream URLs: {err}");
                Self::default()
            }
        }
    }

    /// Stores the map. An empty map deletes the key.
    pub fn store(&self) -> Result<(), String> {
        if self.entries.is_empty() {
            let _ = kv::delete(MAP_KEY);
            return Ok(());
        }
        kv::set_json(MAP_KEY, self).map_err(|err| format!("the logo map could not be stored: {err}"))
    }

    /// The cached URL of `url`, if the map holds one.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<&str> { self.entries.get(url).map(String::as_str) }

    /// Drops every entry whose upstream URL is not in `candidates`.
    pub fn retain_candidates(&mut self, candidates: &BTreeSet<String>) {
        self.entries.retain(|url, _| candidates.contains(url));
    }

    /// The number of mapped URLs.
    #[must_use]
    pub fn len(&self) -> usize { self.entries.len() }

    /// Whether the map holds no URL.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }
}

/// The URL to emit for `url`: the cached one when the map holds it, else the
/// upstream URL unchanged.
#[must_use]
pub fn mapped<'a>(map: &'a LogoMap, url: &'a str) -> &'a str { map.get(url).unwrap_or(url) }

/// Whether a URL is an absolute fetch the host can cache.
#[must_use]
pub fn is_cacheable(url: &str) -> bool {
    let url = url.trim();
    !url.is_empty() && url.len() <= MAX_URL_BYTES && (url.starts_with("https://") || url.starts_with("http://"))
}

fn insert(urls: &mut BTreeSet<String>, url: &str) {
    let url = url.trim();
    if is_cacheable(url) {
        urls.insert(url.to_string());
    }
}

/// What one [`cache_urls`] pass did.
#[derive(Debug)]
pub struct CacheRun {
    pub map: LogoMap,
    /// URLs the host cached in this pass.
    pub cached: usize,
    /// URLs the host refused or could not fetch in this pass.
    pub failed: usize,
    /// URLs skipped because the stored map is full.
    pub skipped: usize,
    /// URLs left for the next run because the pass ran out of time.
    pub deferred: usize,
}

fn roughly_encoded_size(map: &LogoMap) -> usize {
    // Two URLs plus JSON syntax per entry.
    map.entries.iter().map(|(original, cached)| original.len() + cached.len() + 8).sum()
}

/// Caches every URL of `urls` the map does not hold yet.
///
/// The pass is deterministic: the input is deduplicated and sorted, so the
/// entries that fit a full map are the same on every run. A failed fetch keeps
/// the upstream URL and is only logged at debug.
#[must_use]
pub fn cache_urls(map: LogoMap, urls: impl IntoIterator<Item = String>) -> CacheRun {
    cache_urls_until(map, urls, None)
}

/// [`cache_urls`] with an optional deadline: no fetch starts once the host
/// clock reaches `deadline_unix`. The URLs it did not reach are counted as
/// deferred and cached by the next run.
#[must_use]
pub fn cache_urls_until(map: LogoMap, urls: impl IntoIterator<Item = String>, deadline_unix: Option<i64>) -> CacheRun {
    let mut map = map;
    let mut size = roughly_encoded_size(&map);
    let mut run = CacheRun { map: LogoMap::default(), cached: 0, failed: 0, skipped: 0, deferred: 0 };
    let unique: BTreeSet<String> = urls.into_iter().filter(|url| is_cacheable(url)).collect();
    for url in unique.into_iter().take(MAX_CANDIDATES) {
        if map.get(&url).is_some() {
            continue;
        }
        if deadline_unix.is_some_and(|deadline| clock::now_unix() >= deadline) {
            run.deferred += 1;
            continue;
        }
        if size + url.len() * 2 + 8 > MAX_MAP_BYTES {
            run.skipped += 1;
            continue;
        }
        match images::cache(&url) {
            Ok(cached) if !cached.trim().is_empty() => {
                size += url.len() + cached.len() + 8;
                map.entries.insert(url, cached);
                run.cached += 1;
            }
            Ok(_) => {
                debug!("the image cache returned no URL for `{url}`; keeping it unchanged");
                run.failed += 1;
            }
            Err(err) => {
                debug!("`{url}` is not cached, keeping the upstream URL: {err}");
                run.failed += 1;
            }
        }
    }
    run.map = map;
    run
}

/// The event template a run renders an event with: the assignment that names
/// it, else the sport's starter.
fn event_template<'a>(templates: &'a PluginTemplates, event: &Event) -> Option<&'a Template> {
    crate::lifecycle::assignment::select_template(&templates.assignments, &event.sport, &event.league)
        .and_then(|selection| templates.template(&selection.template))
        .or_else(|| templates.event_template(&event.sport, &event.league))
}

/// The art URLs one event's template resolves around it.
fn event_art_urls(
    templates: &PluginTemplates,
    resolver: &TemplateResolver,
    event: &Event,
    urls: &mut BTreeSet<String>,
) {
    let Some(template) = event_template(templates, event) else { return };
    let (context, _) = pipeline::event_context(event, true, None);
    let art = [
        Some(template.art()),
        template.event_channel_logo_url.as_deref(),
        template.pregame_fallback.art_url.as_deref(),
        template.postgame_fallback.art_url.as_deref(),
        template.idle_content.art_url.as_deref(),
    ];
    for url in art.into_iter().flatten().filter(|url| !url.trim().is_empty()) {
        insert(urls, &resolver.resolve_art(url, &context));
    }
}

fn cached_team_lists(settings: &Settings) -> BTreeMap<String, Vec<Team>> {
    let mut teams: BTreeMap<String, Vec<Team>> = BTreeMap::new();
    for config in settings.teams() {
        teams.entry(config.league.clone()).or_insert_with(|| cache::load_teams(&config.league).unwrap_or_default());
    }
    teams
}

/// Every logo URL the plugin can emit with the cached data in hand.
///
/// The set covers the league logos of the curated table, the team logos of the
/// cached events and team lists, the event templates' channel logo and art,
/// and every icon the configured team guides render.
#[must_use]
pub fn candidates(settings: &Settings) -> Vec<String> {
    let tz = settings.timezone_or_utc();
    let now = clock::now_unix();
    let templates = settings.templates();
    let render: RenderSettings = templates.render.settings(tz, now);
    let resolver = TemplateResolver::new(render.clone());
    let mut urls: BTreeSet<String> = BTreeSet::new();

    let insert_art = |urls: &mut BTreeSet<String>, url: &str| {
        insert(urls, &apply_art_base_url(url, &render.art_base_url));
    };
    let insert_art_opt = |urls: &mut BTreeSet<String>, url: Option<&str>| {
        if let Some(url) = url {
            insert_art(urls, url);
        }
    };

    let codes = settings.all_league_codes();
    for code in &codes {
        insert_art(&mut urls, &league_info::league_logo(code));
    }

    let events = pipeline::cached_events(settings, &codes, &tz, now);
    for event in events.values() {
        insert_art_opt(&mut urls, event.home.logo_url.as_deref());
        insert_art_opt(&mut urls, event.away.logo_url.as_deref());
        event_art_urls(&templates, &resolver, event, &mut urls);
    }

    let team_lists = cached_team_lists(settings);
    for teams in team_lists.values() {
        for team in teams {
            insert_art_opt(&mut urls, team.logo_url.as_deref());
        }
    }

    let catalog = TeamCatalog::new(settings, team_lists);
    let (entries, _omitted) = catalog.entries();
    for url in team::logo_urls(settings, tz, now, &entries) {
        insert(&mut urls, &url);
    }

    urls.into_iter().collect()
}

/// Caches every candidate logo and stores the mapping; `Ok` carries a short
/// report line for the task.
pub fn refresh(settings: &Settings, deadline_unix: i64) -> Result<String, String> {
    if !settings.cache_logos() {
        return Ok("logo caching is off".to_string());
    }
    let before = LogoMap::load();
    let candidates: BTreeSet<String> = candidates(settings).into_iter().collect();
    // The map is rebuilt from the current candidates every run: a logo no
    // channel can emit any more does not keep its row forever.
    let mut current = before.clone();
    current.retain_candidates(&candidates);
    let run = cache_urls_until(current, candidates, Some(deadline_unix));
    if run.map != before {
        run.map.store()?;
    }
    let mut parts = Vec::new();
    if run.cached > 0 {
        parts.push(format!("{} logo(s) cached", run.cached));
    }
    if run.failed > 0 {
        parts.push(format!("{} logo fetch(es) failed", run.failed));
    }
    if run.skipped > 0 {
        parts.push(format!("{} logo(s) skipped, the map is full", run.skipped));
    }
    if run.deferred > 0 {
        parts.push(format!("{} logo(s) deferred to the next run", run.deferred));
    }
    Ok(parts.join(", "))
}

/// Rewrites one managed channel's logo through the map.
pub fn apply_channel(map: &LogoMap, channel: &mut ManagedChannelV11) {
    if !channel.value.logo.is_empty() {
        channel.value.logo = mapped(map, &channel.value.logo).to_string();
    }
}

/// Rewrites one programme icon through the map.
pub fn apply_programme(map: &LogoMap, programme: &mut EpgProgrammeV11) {
    if let Some(icon) = programme.icon.as_deref() {
        let cached = mapped(map, icon);
        if cached != icon {
            programme.icon = Some(cached.to_string());
        }
    }
}

/// Rewrites one guide channel icon through the map.
pub fn apply_guide_channel(map: &LogoMap, channel: &mut EpgChannel) {
    if let Some(icon) = channel.icon.as_deref() {
        let cached = mapped(map, icon);
        if cached != icon {
            channel.icon = Some(cached.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    fn map_of(entries: &[(&str, &str)]) -> LogoMap {
        LogoMap { entries: entries.iter().map(|(from, to)| ((*from).to_string(), (*to).to_string())).collect() }
    }

    #[test]
    fn only_absolute_web_urls_are_fetched() {
        assert!(is_cacheable("https://a.example/logo.png"));
        assert!(is_cacheable("http://a.example/logo.png"));
        assert!(!is_cacheable(""));
        assert!(!is_cacheable("   "));
        assert!(!is_cacheable("/cache/logo.png"));
        assert!(!is_cacheable("logo.png"));
        assert!(!is_cacheable(&format!("https://a.example/{}", "x".repeat(MAX_URL_BYTES))));
    }

    #[test]
    fn the_map_returns_the_cached_url_and_keeps_unknown_ones() {
        let map = map_of(&[("https://a.example/1.png", "/cache/1.png")]);
        assert_eq!(mapped(&map, "https://a.example/1.png"), "/cache/1.png");
        assert_eq!(mapped(&map, "https://a.example/2.png"), "https://a.example/2.png");
        assert_eq!(map.len(), 1);
        assert!(!map.is_empty());
        assert!(LogoMap::default().is_empty());
    }

    #[test]
    fn a_failed_fetch_keeps_the_upstream_url() {
        mock::reset();
        mock::set_cached_image("https://a.example/broken.png", Err("refused"));
        mock::set_cached_image("https://a.example/fine.png", Ok("/cache/fine.png"));
        let run = cache_urls(
            LogoMap::default(),
            vec![
                "https://a.example/broken.png".to_string(),
                "https://a.example/fine.png".to_string(),
                "/relative/ignored.png".to_string(),
                "https://a.example/fine.png".to_string(),
            ],
        );
        assert_eq!(run.cached, 1);
        assert_eq!(run.failed, 1);
        assert_eq!(run.skipped, 0);
        assert_eq!(run.map.get("https://a.example/fine.png"), Some("/cache/fine.png"));
        assert_eq!(run.map.get("https://a.example/broken.png"), None);
        assert_eq!(run.map.get("/relative/ignored.png"), None);
    }

    #[test]
    fn a_cached_url_is_not_fetched_again() {
        mock::reset();
        let map = map_of(&[("https://a.example/1.png", "/cache/1.png")]);
        let run = cache_urls(map.clone(), vec!["https://a.example/1.png".to_string()]);
        assert_eq!(run.cached, 0);
        assert_eq!(run.map, map);
        assert!(mock::cached_images().is_empty());
    }

    #[test]
    fn the_map_stops_at_its_byte_budget() {
        mock::reset();
        let padding = "p".repeat(400);
        let existing: Vec<(String, String)> = (0..700)
            .map(|index| {
                (
                    format!("https://a.example/{padding}/{index:0>6}/original.png"),
                    format!("/cache/{padding}/{index:0>6}.png"),
                )
            })
            .collect();
        let mut map = LogoMap::default();
        for (from, to) in existing {
            map.entries.insert(from, to);
        }
        let run = cache_urls(map, vec!["https://a.example/new.png".to_string()]);
        assert_eq!(run.cached, 0);
        assert_eq!(run.skipped, 1);
        assert_eq!(run.map.len(), 700);
    }

    #[test]
    fn the_map_is_rebuilt_from_the_current_candidates() {
        let mut map = map_of(&[
            ("https://a.example/keep.png", "/cache/keep.png"),
            ("https://a.example/gone.png", "/cache/gone.png"),
        ]);
        let candidates: BTreeSet<String> = ["https://a.example/keep.png".to_string()].into_iter().collect();
        map.retain_candidates(&candidates);
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("https://a.example/keep.png"), Some("/cache/keep.png"));
        assert_eq!(map.get("https://a.example/gone.png"), None);
    }

    #[test]
    fn the_logo_pass_stops_at_its_deadline_and_defers_the_rest() {
        mock::reset();
        mock::set_now(1_000);
        let run = cache_urls_until(
            LogoMap::default(),
            vec!["https://a.example/1.png".to_string(), "https://a.example/2.png".to_string()],
            Some(1_000),
        );
        assert_eq!(run.cached, 0);
        assert_eq!(run.deferred, 2);
        assert!(mock::cached_images().is_empty(), "no fetch starts once the deadline has passed");
    }

    #[test]
    fn the_map_round_trips_through_kv() {
        mock::reset();
        let map = map_of(&[("https://a.example/1.png", "/cache/1.png")]);
        map.store().expect("the map stores");
        assert_eq!(LogoMap::load(), map);
        LogoMap::default().store().expect("an empty map stores");
        assert!(LogoMap::load().is_empty());
    }

    #[test]
    fn applications_rewrite_logos_and_icons_only_when_mapped() {
        let map = map_of(&[("https://a.example/logo.png", "/cache/logo.png")]);
        let mut channel = ManagedChannelV11 {
            id: "c1".to_string(),
            source_input: "in".to_string(),
            value: Channel {
                handle: 1,
                name: "Channel".to_string(),
                title: String::new(),
                group: "Sports".to_string(),
                url: "https://provider.example/1.ts".to_string(),
                epg_id: None,
                logo: "https://a.example/logo.png".to_string(),
                chno: Some(101),
                item_type: ItemType::Live,
                cluster: Cluster::Live,
                input_name: "in".to_string(),
                input_stream_id: "1".to_string(),
                extra: Vec::new(),
            },
            failover_group: None,
        };
        apply_channel(&map, &mut channel);
        assert_eq!(channel.value.logo, "/cache/logo.png");

        let mut programme = EpgProgrammeV11 {
            channel: "c1".to_string(),
            start: 0,
            stop: 1,
            title: None,
            description: None,
            categories: Vec::new(),
            catchup_id: None,
            icon: Some("https://a.example/none.png".to_string()),
            is_live: false,
            is_new: false,
            previously_shown: false,
            extra: Vec::new(),
            sub_title: None,
            episode_nums: Vec::new(),
        };
        apply_programme(&map, &mut programme);
        assert_eq!(programme.icon.as_deref(), Some("https://a.example/none.png"));

        let mut guide = EpgChannel {
            id: "g1".to_string(),
            names: vec!["Guide".to_string()],
            icon: Some("https://a.example/logo.png".to_string()),
        };
        apply_guide_channel(&map, &mut guide);
        assert_eq!(guide.icon.as_deref(), Some("/cache/logo.png"));
    }

    #[test]
    fn candidates_normalize_relative_league_and_team_fallback_logos() {
        mock::reset();
        // 2026-11-29T12:00Z
        const NOW: i64 = 1_795_953_600;
        mock::set_now(NOW);
        let event = Event {
            id: "evt-olympics".to_string(),
            league: "olympics-mens-ice-hockey".to_string(),
            sport: "hockey".to_string(),
            name: "Team A vs Team B".to_string(),
            start_unix: NOW + 3600,
            home: Team { id: "1".to_string(), logo_url: Some("logos/home.png".to_string()), ..Team::default() },
            away: Team { id: "2".to_string(), logo_url: Some("logos/away.png".to_string()), ..Team::default() },
            ..Event::default()
        };
        cache::store("olympics-mens-ice-hockey", 20261129, &[event], cache::TTL_TODAY_SECS)
            .expect("the event day caches");

        let with_base = Settings::parse(
            r#"{
                "leagues":["olympics-mens-ice-hockey"],
                "timezone":"UTC",
                "days_ahead":1,
                "templates":{"art_base_url":"https://art.example"}
            }"#,
        )
        .expect("settings parse");
        let urls = candidates(&with_base);
        assert!(urls.iter().any(|url| url == "https://art.example/olympics-2026.png"), "{urls:?}");
        assert!(urls.iter().any(|url| url == "https://art.example/logos/home.png"), "{urls:?}");
        assert!(urls.iter().any(|url| url == "https://art.example/logos/away.png"), "{urls:?}");

        let empty_base = Settings::parse(
            r#"{
                "leagues":["olympics-mens-ice-hockey"],
                "timezone":"UTC",
                "days_ahead":1
            }"#,
        )
        .expect("settings parse");
        let urls = candidates(&empty_base);
        assert!(!urls.iter().any(|url| url.contains("olympics-2026.png")), "{urls:?}");
        assert!(!urls.iter().any(|url| url.contains("logos/home.png")), "{urls:?}");
        assert!(!urls.iter().any(|url| url.contains("logos/away.png")), "{urls:?}");
    }
}
