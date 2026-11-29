//! Fixture: v1-1 EPG transform and enrich hooks carrying `sub_title` and
//! `episode_nums`.
//!
//! Settings JSON selects the behaviour:
//! * `transform-programmes`: `transform_category` replaces categories;
//!   `shift_start` shifts `start` and `stop`; `transform_bomb` returns that
//!   many copies of the first programme.
//! * `enrich-programmes`: `shift_start` shifts `start` and `stop`;
//!   `inject_start` / `inject_title` / `inject_sub_title` /
//!   `inject_episode_value` / `inject_episode_system` / `inject_channel` add
//!   one synthetic programme carrying `sub_title` and `episode_nums`.

wit_bindgen::generate!({
    path: ["../../wit", "wit"],
    world: "tuliprox:epg-probe-v1-1/epg-probe-v1-1",
    generate_all,
});

use exports::tuliprox::plugin::{epg_enrich_hooks_v1_1, epg_transform_hooks_v1_1, lifecycle};
use serde_json::{Map, Value};
use std::sync::Mutex;
use tuliprox::plugin::{
    epg_types::EpgCategory,
    epg_types_v1_1::{EpgEpisodeNum, EpgProgrammeV11},
    host,
    types::LogLevel,
};

const INJECTED_LENGTH_SECS: i64 = 600;

static SETTINGS: Mutex<Option<Map<String, Value>>> = Mutex::new(None);

struct EpgProbeV11;

fn settings() -> Map<String, Value> {
    SETTINGS.lock().ok().and_then(|guard| guard.clone()).unwrap_or_default()
}

fn text(settings: &Map<String, Value>, key: &str) -> Option<String> {
    settings.get(key).and_then(Value::as_str).map(ToString::to_string)
}

impl lifecycle::Guest for EpgProbeV11 {
    fn init(config: String) -> Result<(), String> {
        let parsed: Value = serde_json::from_str(&config).unwrap_or(Value::Null);
        if let Ok(mut guard) = SETTINGS.lock() {
            *guard = Some(parsed.as_object().cloned().unwrap_or_default());
        }
        host::log(LogLevel::Debug, "epg-probe-v1-1 initialised");
        Ok(())
    }
}

impl epg_transform_hooks_v1_1::Guest for EpgProbeV11 {
    fn transform_programmes(
        _source: String,
        programmes: Vec<EpgProgrammeV11>,
    ) -> Result<Vec<EpgProgrammeV11>, String> {
        let settings = settings();
        if let (Some(count), Some(first)) = (settings.get("transform_bomb").and_then(Value::as_u64), programmes.first()) {
            return Ok((0..count).map(|_| first.clone()).collect());
        }
        let category = text(&settings, "transform_category");
        let shift = settings.get("shift_start").and_then(Value::as_i64).unwrap_or(0);
        if category.is_none() && shift == 0 {
            return Ok(programmes);
        }
        Ok(programmes
            .into_iter()
            .map(|mut programme| {
                if let Some(category) = &category {
                    programme.categories = vec![EpgCategory { value: category.clone(), lang: None }];
                }
                programme.start += shift;
                programme.stop += shift;
                programme
            })
            .collect())
    }
}

impl epg_enrich_hooks_v1_1::Guest for EpgProbeV11 {
    fn enrich_programmes(
        channel_id: String,
        mut programmes: Vec<EpgProgrammeV11>,
    ) -> Result<Vec<EpgProgrammeV11>, String> {
        let settings = settings();
        let shift = settings.get("shift_start").and_then(Value::as_i64).unwrap_or(0);
        if shift != 0 {
            for programme in &mut programmes {
                programme.start += shift;
                programme.stop += shift;
            }
        }
        let Some(start) = settings.get("inject_start").and_then(Value::as_i64) else {
            return Ok(programmes);
        };
        if text(&settings, "inject_channel").is_some_and(|only| !only.eq_ignore_ascii_case(&channel_id)) {
            return Ok(programmes);
        }
        let episode_nums = text(&settings, "inject_episode_value")
            .map(|value| vec![EpgEpisodeNum { system: text(&settings, "inject_episode_system"), value }])
            .unwrap_or_default();
        programmes.push(EpgProgrammeV11 {
            channel: channel_id,
            start,
            stop: start + INJECTED_LENGTH_SECS,
            title: Some(text(&settings, "inject_title").unwrap_or_else(|| "Injected".to_string())),
            description: None,
            categories: Vec::new(),
            catchup_id: None,
            icon: None,
            is_live: false,
            is_new: false,
            previously_shown: false,
            extra: Vec::new(),
            sub_title: text(&settings, "inject_sub_title"),
            episode_nums,
        });
        Ok(programmes)
    }
}

export!(EpgProbeV11);
