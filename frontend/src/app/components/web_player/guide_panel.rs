use super::{programme_progress_percent, running_programme};
use crate::{
    app::components::ToggleSwitch,
    i18n::{use_active_locale, use_translation},
    utils::{get_local_storage_item, set_local_storage_item},
};
#[cfg(not(target_arch = "wasm32"))]
use chrono::TimeZone;
use gloo_timers::callback::Timeout;
use shared::model::UserLiveGuideProgrammeDto;
use std::rc::Rc;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;
use yew::prelude::*;

/// Local storage key of the programme line shown when a live channel starts. Missing means on.
pub(super) const OSD_KEY: &str = "tp-web-live-programme-osd";
/// Programmes listed below the running one in the panel.
pub(super) const MAX_NEXT_PROGRAMMES: usize = 15;
/// Look-back of the panel window in seconds.
const WINDOW_BEFORE_SECS: i64 = 2 * 3600;
/// Length of the panel window in seconds.
const WINDOW_SECS: i64 = 24 * 3600;

/// Whether the programme line shows when a channel starts: on unless the stored setting says off.
pub(super) fn osd_enabled() -> bool { get_local_storage_item(OSD_KEY).is_none_or(|value| value != "0") }

/// Keeps the setting in the browser like the other settings of the live page.
pub(super) fn store_osd_enabled(enabled: bool) { set_local_storage_item(OSD_KEY, if enabled { "1" } else { "0" }) }

/// The window the panel asks for: about a day around now, within the server limit.
pub(super) fn panel_window(now: i64) -> (i64, i64) {
    let from = now.saturating_sub(WINDOW_BEFORE_SECS);
    (from, from.saturating_add(WINDOW_SECS))
}

/// The running programme and the ones after it, at most `limit` entries, as indices into `programmes`.
/// Without a running programme the list starts with the next upcoming one.
pub(super) fn programme_split(
    programmes: &[UserLiveGuideProgrammeDto],
    now: i64,
    limit: usize,
) -> (Option<usize>, Vec<usize>) {
    let running = programmes.iter().position(|programme| programme.start_ts <= now && now < programme.stop_ts);
    let first_next = running.map_or_else(
        || programmes.iter().position(|programme| programme.stop_ts > now).unwrap_or(programmes.len()),
        |index| index + 1,
    );
    let next = (first_next..programmes.len()).filter(|&index| programmes[index].stop_ts > now).take(limit).collect();
    (running, next)
}

/// A time of day in the active language. Outside the browser there is no locale machinery.
#[allow(clippy::cast_precision_loss)]
pub(super) fn format_time_of_day(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        let options = js_sys::Object::new();
        for part in ["hour", "minute"] {
            // Setting a property of a new object cannot fail.
            let _ = js_sys::Reflect::set(&options, &part.into(), &"2-digit".into());
        }
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_string(locale, &options).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        chrono::Local.timestamp_opt(ts, 0).single().map_or_else(String::new, |time| time.format("%H:%M").to_string())
    }
}

/// A date and time in the active language and the browser time zone.
#[allow(clippy::cast_precision_loss)]
pub(super) fn format_date_time(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        let options = js_sys::Object::new();
        for (part, value) in
            [("year", "numeric"), ("month", "short"), ("day", "numeric"), ("hour", "2-digit"), ("minute", "2-digit")]
        {
            // Setting a property of a new object cannot fail.
            let _ = js_sys::Reflect::set(&options, &part.into(), &value.into());
        }
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_string(locale, &options).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        chrono::Local
            .timestamp_opt(ts, 0)
            .single()
            .map_or_else(String::new, |time| time.format("%Y-%m-%d %H:%M").to_string())
    }
}

/// A month and year in the active language and the browser time zone.
#[allow(clippy::cast_precision_loss)]
pub(super) fn format_month(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        let options = js_sys::Object::new();
        for (part, value) in [("year", "numeric"), ("month", "long")] {
            // Setting a property of a new object cannot fail.
            let _ = js_sys::Reflect::set(&options, &part.into(), &value.into());
        }
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_string(locale, &options).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        chrono::Local.timestamp_opt(ts, 0).single().map_or_else(String::new, |time| time.format("%B %Y").to_string())
    }
}

/// "HH:MM - HH:MM" of a programme in the active language.
pub(super) fn programme_range(programme: &UserLiveGuideProgrammeDto, locale: &str) -> String {
    format!("{} - {}", format_time_of_day(programme.start_ts, locale), format_time_of_day(programme.stop_ts, locale))
}

/// The line shown when a channel starts: its name and the running programme with its time.
pub(super) fn osd_line(
    channel_name: &str,
    programmes: &[UserLiveGuideProgrammeDto],
    now: i64,
    locale: &str,
) -> Option<String> {
    let programme = running_programme(programmes, now)?;
    let range = programme_range(programme, locale);
    let title = programme.title.trim();
    Some(if title.is_empty() {
        format!("{channel_name} ({range})")
    } else {
        format!("{channel_name}: {title} ({range})")
    })
}

#[derive(Properties, Clone, PartialEq)]
pub(super) struct ProgrammePanelProps {
    pub channel_name: String,
    pub programmes: Rc<Vec<UserLiveGuideProgrammeDto>>,
    pub osd_enabled: bool,
    pub on_osd_change: Callback<bool>,
}

/// The programmes of the channel whose picture the panel covers: the running one on top, then the next ones.
#[component]
pub(super) fn ProgrammePanel(props: &ProgrammePanelProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let minute = use_state(|| 0_u32);
    {
        let minute = minute.clone();
        use_effect_with(*minute, move |count| {
            let count = *count;
            let next = Timeout::new(60_000, move || minute.set(count.wrapping_add(1)));
            move || drop(next)
        });
    }
    let now = chrono::Utc::now().timestamp();
    let (running, next) = programme_split(&props.programmes, now, MAX_NEXT_PROGRAMMES);
    let on_osd_change = props.on_osd_change.clone();
    let setting = html! {
        <div class="tp__web-player-stage__guide-setting">
            <ToggleSwitch
                value={props.osd_enabled}
                aria_label={Some(translate.t("LABEL.WEB_PLAYER_SHOW_PROGRAMME_ON_START"))}
                on_change={on_osd_change}
            />
            <span>{ translate.t("LABEL.WEB_PLAYER_SHOW_PROGRAMME_ON_START") }</span>
        </div>
    };
    if props.programmes.is_empty() {
        return html! {
            <div class="tp__web-player-stage__guide-panel">
                <h3>{ &props.channel_name }</h3>
                <p>{ translate.t("MESSAGES.WEB_PLAYER.NO_PROGRAMME_INFO") }</p>
                { setting }
            </div>
        };
    }
    let range_of = |index: usize| programme_range(&props.programmes[index], &locale.code);
    let running_html = running.map_or_else(Html::default, |index| {
        let programme = &props.programmes[index];
        let percent = programme_progress_percent(now, programme.start_ts, programme.stop_ts).unwrap_or_default();
        html! {
            <div class="tp__web-player-stage__guide-now">
                <strong>{ &programme.title }</strong>
                <span class="tp__web-player-stage__guide-time">{ range_of(index) }</span>
                <div class="tp__web-player-stage__guide-progress" role="progressbar"
                    aria-valuemin="0" aria-valuemax="100" aria-valuenow={percent.to_string()}>
                    <span style={format!("width: {percent}%")} />
                </div>
                if !programme.description.trim().is_empty() {
                    <p>{ &programme.description }</p>
                }
            </div>
        }
    });
    html! {
        <div class="tp__web-player-stage__guide-panel">
            <h3>{ &props.channel_name }</h3>
            { running_html }
            <ul class="tp__web-player-stage__guide-list">
                { for next.iter().map(|&index| {
                    let programme = &props.programmes[index];
                    html! {
                        <li>
                            <span class="tp__web-player-stage__guide-time">{ range_of(index) }</span>
                            <div class="tp__web-player-stage__guide-entry">
                                <strong>{ &programme.title }</strong>
                                if !programme.description.trim().is_empty() {
                                    <p>{ &programme.description }</p>
                                }
                            </div>
                        </li>
                    }
                }) }
            </ul>
            { setting }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(title: &str, start_ts: i64, stop_ts: i64) -> UserLiveGuideProgrammeDto {
        UserLiveGuideProgrammeDto {
            start: String::new(),
            start_ts,
            stop: String::new(),
            stop_ts,
            title: title.to_string(),
            description: String::new(),
        }
    }

    #[test]
    fn the_panel_window_spans_about_a_day() {
        assert_eq!(panel_window(1_800_000_000), (1_800_000_000 - 7_200, 1_800_000_000 - 7_200 + 86_400));
        let (from, to) = panel_window(1_800_000_000);
        assert!(to - from <= 48 * 3600, "inside the server limit");
    }

    #[test]
    fn the_split_finds_the_running_and_the_next_programmes() {
        let programmes: Vec<_> =
            [(100, 200), (200, 300), (300, 400), (400, 500)].into_iter().map(|(s, e)| programme("P", s, e)).collect();
        // Running is the one that began and not yet ended; the next ones follow it.
        assert_eq!(programme_split(&programmes, 250, 15), (Some(1), vec![2, 3]));
        // At the exact end the next one runs, at the exact start it has begun.
        assert_eq!(programme_split(&programmes, 300, 15), (Some(2), vec![3]));
        assert_eq!(programme_split(&programmes, 200, 15), (Some(1), vec![2, 3]));
        // Before everything: no running programme, the list starts with the upcoming one.
        assert_eq!(programme_split(&programmes, 50, 15), (None, vec![0, 1, 2, 3]));
        // After everything: nothing is left.
        assert_eq!(programme_split(&programmes, 500, 15), (None, Vec::<usize>::new()));
        assert_eq!(programme_split(&[], 250, 15), (None, Vec::<usize>::new()));
        // The list is cut at the panel limit.
        let many: Vec<_> = (0..20).map(|i| programme("P", i * 100, i * 100 + 100)).collect();
        let (running, next) = programme_split(&many, 50, MAX_NEXT_PROGRAMMES);
        assert_eq!((running, next.len(), *next.last().expect("last next")), (Some(0), 15, 15));
    }

    #[test]
    fn the_osd_line_names_the_channel_and_the_running_programme() {
        let programmes = vec![programme("Match", 100, 200), programme("", 200, 300)];
        let line = osd_line("News One", &programmes, 150, "en").expect("running programme");
        assert!(line.starts_with("News One: Match ("), "{line}");
        assert!(line.ends_with(')'));
        let untitled = osd_line("News One", &programmes, 250, "en").expect("running programme");
        assert!(untitled.starts_with("News One ("), "{untitled}");
        assert!(osd_line("News One", &programmes, 100, "en").is_some(), "begins now");
        assert_eq!(osd_line("News One", &programmes, 500, "en"), None);
        assert_eq!(osd_line("News One", &[], 150, "en"), None);
    }
}
