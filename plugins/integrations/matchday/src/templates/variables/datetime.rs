//! Date and time variables, rendered in the configured timezone.

use crate::templates::{
    context::{GameContext, RenderSettings, TemplateContext},
    variables::util,
};
use chrono::{DateTime, Timelike};

/// What a time variable prints when the start time is not announced.
pub const TIME_TBD: &str = "TBD";

fn local(game: Option<&GameContext>, settings: &RenderSettings) -> Option<DateTime<chrono_tz::Tz>> {
    let event = util::event(game)?;
    DateTime::from_timestamp(event.start_unix, 0).map(|instant| instant.with_timezone(&settings.timezone))
}

fn now_local(settings: &RenderSettings) -> Option<DateTime<chrono_tz::Tz>> {
    DateTime::from_timestamp(settings.now_unix, 0).map(|instant| instant.with_timezone(&settings.timezone))
}

/// Formats a time according to the display settings.
#[must_use]
pub fn format_time(unix: i64, settings: &RenderSettings) -> String {
    let Some(instant) = DateTime::from_timestamp(unix, 0) else {
        return String::new();
    };
    let local = instant.with_timezone(&settings.timezone);
    let time = if settings.time_format_24h {
        local.format("%H:%M").to_string()
    } else {
        local.format("%-I:%M %p").to_string()
    };
    if settings.show_timezone {
        format!("{time} {}", local.format("%Z"))
    } else {
        time
    }
}

pub fn game_date(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| date_text(&dt, s)).unwrap_or_default()
}

pub fn game_date_short(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| short_date_text(&dt, s)).unwrap_or_default()
}

/// "Friday, July 10, 2026".
fn date_text(dt: &DateTime<chrono_tz::Tz>, _: &RenderSettings) -> String { dt.format("%A, %B %-d, %Y").to_string() }

/// "Jul 10".
fn short_date_text(dt: &DateTime<chrono_tz::Tz>, _: &RenderSettings) -> String { dt.format("%b %-d").to_string() }

pub fn year(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| dt.format("%Y").to_string()).unwrap_or_default()
}

pub fn month(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| dt.format("%-m").to_string()).unwrap_or_default()
}

pub fn day(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| dt.format("%-d").to_string()).unwrap_or_default()
}

pub fn game_day(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| dt.format("%A").to_string()).unwrap_or_default()
}

pub fn game_day_short(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    local(game, s).map(|dt| dt.format("%a").to_string()).unwrap_or_default()
}

pub fn game_time(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.time_tbd {
        return TIME_TBD.to_string();
    }
    format_time(event.start_unix, s)
}

/// "Day 2" for a match played over several days, else empty. The guide renders each
/// day with the event anchored to the start of that day.
pub fn match_day(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game)
        .and_then(|event| {
            crate::lifecycle::timing::match_days(event).into_iter().find(|day| day.start_unix == event.start_unix)
        })
        .map(|day| day.name.clone())
        .unwrap_or_default()
}

pub fn days_until(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let (Some(game_date), Some(now)) = (local(game, s), now_local(s)) else {
        return String::new();
    };
    let delta = game_date.date_naive().signed_duration_since(now.date_naive()).num_days();
    delta.max(0).to_string()
}

/// `today`/`tonight` for a same-day game; otherwise the relative-day ladder.
pub fn relative_day(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    relative(game, s, false)
}

pub fn relative_day_title(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    relative(game, s, true)
}

pub fn today_tonight(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    relative_day(ctx, game, s)
}

pub fn today_tonight_title(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    relative_day_title(ctx, game, s)
}

fn relative(game: Option<&GameContext>, settings: &RenderSettings, title: bool) -> String {
    let (Some(game_date), Some(now)) = (local(game, settings), now_local(settings)) else {
        return String::new();
    };
    let delta = game_date.date_naive().signed_duration_since(now.date_naive()).num_days();
    let evening = game_date.hour() >= 17;
    if delta <= 0 {
        match (title, evening) {
            (true, true) => "Tonight",
            (true, false) => "Today",
            (false, true) => "tonight",
            (false, false) => "today",
        }
        .into()
    } else if delta == 1 {
        if title { "Tomorrow" } else { "tomorrow" }.into()
    } else if delta <= 6 {
        game_date.format("%A").to_string()
    } else {
        short_date_text(&game_date, settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};
    use chrono_tz::Tz;

    fn ctx(start_unix: i64) -> (TemplateContext, Option<GameContext>) {
        let ev = event(
            team("h", "Field", "Field", "FLD", "nascar-cup", "racing"),
            team("a", "Field", "Field", "FLD", "nascar-cup", "racing"),
            "nascar-cup",
            "racing",
            start_unix,
        );
        let game = Some(GameContext::event(ev));
        (TemplateContext::empty(), game)
    }

    fn settings(now_unix: i64) -> RenderSettings {
        RenderSettings {
            timezone: "America/New_York".parse::<Tz>().expect("tz"),
            now_unix,
            ..RenderSettings::default()
        }
    }

    #[test]
    fn times_render_in_the_configured_zone() {
        // 2026-07-10T19:00Z is 3:00 PM EDT.
        let start = 1_783_710_000;
        let (c, game) = ctx(start);
        let s = settings(0);
        assert_eq!(game_time(&c, game.as_ref(), &s), "3:00 PM EDT");
        assert_eq!(game_date(&c, game.as_ref(), &s), "Friday, July 10, 2026");
        assert_eq!(game_date_short(&c, game.as_ref(), &s), "Jul 10");
        assert_eq!(year(&c, game.as_ref(), &s), "2026");
        assert_eq!(month(&c, game.as_ref(), &s), "7");
        assert_eq!(day(&c, game.as_ref(), &s), "10");
        assert_eq!(game_day(&c, game.as_ref(), &s), "Friday");
        assert_eq!(game_day_short(&c, game.as_ref(), &s), "Fri");
    }

    #[test]
    fn a_24_hour_clock_and_no_zone() {
        let (c, game) = ctx(1_783_710_000);
        let s = RenderSettings { time_format_24h: true, show_timezone: false, ..settings(0) };
        assert_eq!(game_time(&c, game.as_ref(), &s), "15:00");
    }

    #[test]
    fn an_unannounced_time_says_tbd() {
        let mut ev = event(
            team("h", "Field", "Field", "FLD", "nfl", "football"),
            team("a", "Field", "Field", "FLD", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        ev.time_tbd = true;
        let game = Some(GameContext::event(ev));
        assert_eq!(game_time(&TemplateContext::empty(), game.as_ref(), &settings(0)), "TBD");
    }

    #[test]
    fn the_relative_day_ladder_follows_the_example() {
        // Saturday 2026-08-08 08:47Z (04:47 EDT).
        let now = 1_786_178_820;
        let s = settings(now);
        let cases = [
            (1_786_303_800, "tomorrow", "Tomorrow"), // Sunday 19:30Z
            (1_786_217_400, "today", "Today"),       // Saturday 19:30Z
            (1_786_231_800, "tonight", "Tonight"),   // Saturday 23:30Z
            (1_786_476_600, "Tuesday", "Tuesday"),   // Tuesday 19:30Z
            (1_787_254_200, "Aug 20", "Aug 20"),     // 2026-08-20 19:30Z
        ];
        for (start, expected, expected_title) in cases {
            let (c, game) = ctx(start);
            assert_eq!(today_tonight(&c, game.as_ref(), &s), expected, "{start}");
            assert_eq!(today_tonight_title(&c, game.as_ref(), &s), expected_title, "{start}");
        }
    }

    #[test]
    fn days_until_counts_local_days_and_never_goes_negative() {
        let now = 1_786_178_820;
        let (c, game) = ctx(1_786_476_600);
        assert_eq!(days_until(&c, game.as_ref(), &settings(now)), "3");
        let (c, game) = ctx(now - 172_800);
        assert_eq!(days_until(&c, game.as_ref(), &settings(now)), "0");
    }

    #[test]
    fn no_event_is_empty() {
        let s = settings(0);
        assert_eq!(game_time(&TemplateContext::empty(), None, &s), "");
        assert_eq!(relative_day(&TemplateContext::empty(), None, &s), "");
    }
}
