use crate::{
    i18n::YewI18n,
    model::{format_number, format_relative_time, relative_time, t_fmt, Translator},
};
use shared::model::{EpgSourceAnalytics, EpgSourceTypeDto};
use yew::prelude::*;

pub fn epg_source_kind_label(kind: EpgSourceTypeDto, translate: &impl Translator) -> String {
    match kind {
        EpgSourceTypeDto::Xmltv => "XMLTV".to_string(),
        EpgSourceTypeDto::Ics => "ICS".to_string(),
        EpgSourceTypeDto::Generated => translate.t("LABEL.EPG_GENERATED"),
    }
}

pub fn format_epg_source_meta(src: &EpgSourceAnalytics, now: u64, translate: &impl Translator) -> String {
    let kind = epg_source_kind_label(src.kind, translate);
    if src.kind == EpgSourceTypeDto::Generated {
        return match src.guide_days {
            Some(0) => format!("{kind} · {}", translate.t("LABEL.PLAYLIST_STATS_GUIDE_ENDED")),
            Some(days) => {
                let days_str = t_fmt(translate, "LABEL.PLAYLIST_STATS_GUIDE_DAYS", &[("days", &days.to_string())]);
                format!("{kind} · {days_str}")
            }
            None => kind,
        };
    }

    if let Some(failed_ts) = src.failed_at {
        let rel = relative_time(failed_ts, now);
        let time_str = format_relative_time(rel, translate);
        let failed_part = t_fmt(translate, "LABEL.PLAYLIST_STATS_LAST_FETCH_FAILED", &[("time", &time_str)]);
        format!("{kind} · {failed_part}")
    } else {
        let days = src.guide_days.unwrap_or(0);
        let days_str = if days == 0 {
            translate.t("LABEL.PLAYLIST_STATS_GUIDE_ENDED")
        } else {
            t_fmt(translate, "LABEL.PLAYLIST_STATS_GUIDE_DAYS", &[("days", &days.to_string())])
        };
        let fetched_ts = src.fetched_at.unwrap_or(now);
        let rel = relative_time(fetched_ts, now);
        let time_str = format_relative_time(rel, translate);
        let fetched_part = t_fmt(translate, "LABEL.PLAYLIST_STATS_FETCHED_AGO", &[("time", &time_str)]);
        format!("{kind} · {days_str} · {fetched_part}")
    }
}

/// Plain render function (no component) so the source rows are borrowed, not cloned into props.
pub fn epg_source_list(sources: &[EpgSourceAnalytics], now: u64, translate: &YewI18n) -> Html {
    html! {
        <div class="tp__playlist-stats__source-list">
            { for sources.iter().enumerate().map(|(index, src)| {
                let is_failed = src.kind != EpgSourceTypeDto::Generated && src.failed_at.is_some();
                let meta_text = format_epg_source_meta(src, now, translate);

                let badge = if is_failed {
                    let tooltip = src.error.as_deref().unwrap_or("Fetch failed");
                    html! {
                        <span class="tp__playlist-stats__badge tp__playlist-stats__badge--error" title={tooltip.to_string()}>
                            {translate.t("LABEL.PLAYLIST_STATS_STATUS_ERROR")}
                        </span>
                    }
                } else {
                    html! {
                        <span class="tp__playlist-stats__badge tp__playlist-stats__badge--ok">
                            {translate.t("LABEL.PLAYLIST_STATS_STATUS_OK")}
                        </span>
                    }
                };

                html! {
                    <div class="tp__playlist-stats__source-list-row" key={index}>
                        <div class="source-info">
                            <span class="source-name">{src.name.as_ref().unwrap_or(&src.label)}</span>
                            if !src.url.is_empty() && src.url != src.label {
                                <span class="source-url" title={src.url.clone()}>{&src.url}</span>
                            }
                            <span class="source-meta">{meta_text}</span>
                        </div>
                        <div class="source-stats">
                            <span class="mapped-count">{format_number(src.mapped_channels)}</span>
                            {badge}
                        </div>
                    </div>
                }
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_translate(key: &str) -> String {
        match key {
            "LABEL.EPG_GENERATED" => "Generated".to_string(),
            "LABEL.PLAYLIST_STATS_GUIDE_DAYS" => "{days} days".to_string(),
            "LABEL.PLAYLIST_STATS_GUIDE_ENDED" => "guide ended".to_string(),
            "LABEL.PLAYLIST_STATS_FETCHED_AGO" => "fetched {time}".to_string(),
            "LABEL.PLAYLIST_STATS_LAST_FETCH_FAILED" => "last fetch failed {time}".to_string(),
            "LABEL.PLAYLIST_STATS_TIME_JUST_NOW" => "just now".to_string(),
            _ => key.to_string(),
        }
    }

    #[test]
    fn generated_source_meta_omits_fetch_time_and_error() {
        let mut src = EpgSourceAnalytics {
            input: "sport".into(),
            label: "sport_events".into(),
            url: String::new(),
            kind: EpgSourceTypeDto::Generated,
            mapped_channels: 12,
            guide_days: Some(3),
            fetched_at: Some(100),
            failed_at: Some(200),
            error: Some("ignored".into()),
            name: Some("sport_events".into()),
        };
        assert_eq!(format_epg_source_meta(&src, 200, &test_translate), "Generated · 3 days");
        src.guide_days = Some(0);
        assert_eq!(format_epg_source_meta(&src, 200, &test_translate), "Generated · guide ended");
        src.guide_days = None;
        assert_eq!(format_epg_source_meta(&src, 200, &test_translate), "Generated");
    }

    #[test]
    fn xmltv_source_meta_keeps_fetch_time_and_error() {
        let src = EpgSourceAnalytics {
            input: "tv".into(),
            label: "guide.xml".into(),
            url: "https://example.invalid/guide.xml".into(),
            kind: EpgSourceTypeDto::Xmltv,
            mapped_channels: 50,
            guide_days: Some(5),
            fetched_at: Some(200),
            failed_at: None,
            error: None,
            name: None,
        };
        assert_eq!(format_epg_source_meta(&src, 200, &test_translate), "XMLTV · 5 days · fetched just now");
    }
}
