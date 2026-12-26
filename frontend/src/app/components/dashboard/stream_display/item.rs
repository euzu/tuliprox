use super::{
    helpers::{build_technical_chips, cluster_icon, is_recording_stream, render_cluster, viewer_columns, ViewerColumn},
    meter::{MeterDisplayKind, StreamMeterBadge},
};
use crate::{
    app::components::{country::display_country_code, AppIcon, Chip, Country, RevealContent, TextButton},
    i18n::{use_translation, YewI18n},
    model::t_fmt,
    services::PlaylistService,
    utils::{format_duration, format_ts},
};
use shared::{
    model::{
        EpgProgrammeDto, StreamEpgItemRequest, StreamEpgResponse, StreamInfo, StreamInfoConfigDto, StreamInfoFields,
        StreamInfoFieldsSet,
    },
    utils::{current_time_secs, strip_port},
};
use std::rc::Rc;
use wasm_bindgen_futures::spawn_local;
use web_sys::MouseEvent;
use yew::prelude::*;

/// Render an EPG start time in the browser's local timezone as `HH:MM`.
/// Takes the raw UTC timestamp from `EpgProgrammeDto::start_timestamp`
/// rather than the backend's pre-formatted display string, so the time
/// shown matches the user's wall clock regardless of the timeshift
/// configured for the stream's cluster.
fn only_time(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    // Use the shared local-time formatter and keep just the `HH:MM`
    // portion. Seconds are dropped to match the compact EPG card layout
    // and stay consistent with the full EPG view's time columns.
    let full = format_ts(ts as u64);
    match full.split_once(' ') {
        Some((_, time)) => time.get(..5).map_or_else(String::new, str::to_string),
        None => String::new(),
    }
}

fn column_class(column: ViewerColumn) -> &'static str {
    match column {
        ViewerColumn::Menu => "tp__stream-display__cell--menu",
        ViewerColumn::User => "tp__stream-display__cell--user",
        ViewerColumn::ClientIp => "tp__stream-display__cell--ip",
        ViewerColumn::Country => "tp__stream-display__cell--country",
        ViewerColumn::Duration => "tp__stream-display__cell--duration",
        ViewerColumn::Bandwidth => "tp__stream-display__cell--bandwidth",
        ViewerColumn::Transferred => "tp__stream-display__cell--transferred",
        ViewerColumn::Player => "tp__stream-display__cell--player",
    }
}

/// One cell of a viewer row: the mobile label (hidden on desktop) over the viewer value.
fn viewer_cell(
    column: ViewerColumn,
    viewer: &StreamViewer,
    head_title: &str,
    on_menu: &Callback<MouseEvent>,
    hide: StreamInfoFieldsSet,
    translate: &YewI18n,
) -> Html {
    let stream = &viewer.stream;
    let value = match column {
        ViewerColumn::Menu => {
            if is_recording_stream(stream) {
                html! {}
            } else {
                html! {
                    <button class="tp__stream-display__menu" onclick={on_menu.clone()} aria-label={translate.t("LABEL.ACTIONS")}>
                        <AppIcon name="Handle" />
                        <span class="tp__stream-display__menu-text">{translate.t("LABEL.ACTIONS")}</span>
                    </button>
                }
            }
        }
        ViewerColumn::User => {
            if is_recording_stream(stream) {
                html! { <span class="tp__stream-display__recording-badge">{translate.t("LABEL.RECORDING")}</span> }
            } else {
                let own_title = (&*stream.channel.title != head_title).then(|| stream.channel.title.to_string());
                html! {
                    <>
                        {viewer_name(stream, viewer.user_comment.clone(), hide)}
                        if let Some(title) = own_title {
                            <span class="tp__stream-display__user-comment">{title}</span>
                        }
                    </>
                }
            }
        }
        ViewerColumn::ClientIp => {
            html! { <span class="tp__stream-display__cell-value--ip">{strip_port(&stream.client_ip).to_string()}</span> }
        }
        ViewerColumn::Country => {
            if display_country_code(stream.country_code.as_deref()).is_some() {
                html! { <Country country_code={stream.country_code.clone()} /> }
            } else {
                html! {}
            }
        }
        ViewerColumn::Duration => {
            let started_at = if stream.started_at == 0 { stream.ts } else { stream.started_at };
            html! {
                <span class="tp__stream-display__duration" data-ts={started_at.to_string()}>
                    {format_duration(current_time_secs().saturating_sub(started_at))}
                </span>
            }
        }
        ViewerColumn::Bandwidth => {
            if stream.meter_uid != 0 {
                html! { <StreamMeterBadge uid={stream.uid} meter_uid={stream.meter_uid} kind={MeterDisplayKind::Bandwidth} /> }
            } else {
                html! {}
            }
        }
        ViewerColumn::Transferred => {
            if stream.meter_uid != 0 {
                html! { <StreamMeterBadge uid={stream.uid} meter_uid={stream.meter_uid} kind={MeterDisplayKind::Transferred} /> }
            } else {
                html! {}
            }
        }
        ViewerColumn::Player => {
            html! { <RevealContent preview={Some(html! { &stream.user_agent })}>{&stream.user_agent}</RevealContent> }
        }
    };
    html! {
        <div class={format!("tp__stream-display__cell {}", column_class(column))}>
            if let Some(key) = column.label_key() {
                <span class="tp__stream-display__cell-label">{translate.t(key)}</span>
            }
            {value}
        </div>
    }
}

fn viewer_name(stream: &StreamInfo, comment: Option<String>, hide: StreamInfoFieldsSet) -> Html {
    html! {
        <>
            <span class="tp__stream-display__username">{stream.username.clone()}</span>
            if !hide.contains(StreamInfoFields::HideUserComment) {
                <span class="tp__stream-display__user-comment"> {format_user_comment(comment)}</span>
            }
        </>
    }
}

/// One viewer of a shared stream that several viewers watch.
#[derive(Clone, PartialEq)]
pub struct StreamViewer {
    pub stream: Rc<StreamInfo>,
    pub user_comment: Option<String>,
}

#[derive(Properties, PartialEq, Clone)]
pub struct StreamDisplayItemProps {
    pub stream: Rc<StreamInfo>,
    pub metrics_enabled: bool,
    pub stream_info: Option<Rc<StreamInfoConfigDto>>,
    pub on_popup_click: Callback<(Rc<StreamInfo>, MouseEvent)>,
    /// Everybody who watches this stream, one entry for a single viewer.
    #[prop_or_default]
    pub viewers: Vec<StreamViewer>,
    /// Whether the card offers switching the active source.
    #[prop_or_default]
    pub show_switch_source: bool,
    #[prop_or_default]
    pub on_switch_click: Callback<(Rc<StreamInfo>, NodeRef)>,
    /// Whether the card offers playing this entry.
    #[prop_or_default]
    pub show_play: bool,
    #[prop_or_default]
    pub on_play_click: Callback<Rc<StreamInfo>>,
}

/// Holds the fetched EPG data and its fetch timestamp for staleness checking.
#[derive(Debug, Clone)]
struct EpgData {
    channel_id: std::sync::Arc<str>,
    target_id: Option<u16>,
    epg_reference_ts: Option<i64>,
    response: StreamEpgResponse,
    fetched_at_secs: u64,
}

impl EpgData {
    fn matches_request(
        &self,
        channel_id: &std::sync::Arc<str>,
        target_id: Option<u16>,
        epg_reference_ts: Option<i64>,
    ) -> bool {
        self.channel_id.as_ref() == channel_id.as_ref()
            && self.target_id == target_id
            && self.epg_reference_ts == epg_reference_ts
    }

    fn is_stale(&self, now_secs: u64) -> bool {
        let age = now_secs.saturating_sub(self.fetched_at_secs);
        age >= 7 * 3600
    }
}

type EpgIntervalEffectDeps = (Option<std::sync::Arc<str>>, Option<u16>, Option<u64>, Option<i64>, bool);
type EpgFetchEffectDeps = (Option<std::sync::Arc<str>>, Option<u16>, bool, Option<i64>, StreamInfoFieldsSet);

fn epg_interval_effect_deps(
    epg_channel_id: &Option<std::sync::Arc<str>>,
    epg_target_id: Option<u16>,
    epg_data: Option<&Rc<EpgData>>,
    epg_reference_ts: Option<i64>,
    hide_epg: bool,
) -> EpgIntervalEffectDeps {
    (epg_channel_id.clone(), epg_target_id, epg_data.map(|data| data.fetched_at_secs), epg_reference_ts, hide_epg)
}

fn epg_fetch_effect_deps(
    epg_channel_id: &Option<std::sync::Arc<str>>,
    epg_target_id: Option<u16>,
    needs_refetch: bool,
    epg_reference_ts: Option<i64>,
    hide_properties: StreamInfoFieldsSet,
) -> EpgFetchEffectDeps {
    (epg_channel_id.clone(), epg_target_id, needs_refetch, epg_reference_ts, hide_properties)
}

fn clear_epg_display_state(
    epg_data: &UseStateHandle<Option<Rc<EpgData>>>,
    current_next: &UseStateHandle<Option<(EpgProgrammeDto, Option<EpgProgrammeDto>)>>,
    needs_refetch: Option<&UseStateHandle<bool>>,
) {
    if epg_data.is_some() {
        epg_data.set(None);
    }
    if current_next.is_some() {
        current_next.set(None);
    }
    if let Some(needs_refetch) = needs_refetch {
        if **needs_refetch {
            needs_refetch.set(false);
        }
    }
}

fn visible_epg_programmes<'a>(
    epg_channel_id: Option<&str>,
    hide_epg: bool,
    current_next: Option<&'a (EpgProgrammeDto, Option<EpgProgrammeDto>)>,
) -> Option<&'a (EpgProgrammeDto, Option<EpgProgrammeDto>)> {
    if hide_epg || epg_channel_id.is_none() {
        return None;
    }
    current_next.filter(|(current, _)| !current.title.is_empty())
}

/// Computes current and next programme from a list of programmes.
fn compute_current_next(
    programmes: &[EpgProgrammeDto],
    now_secs: i64,
) -> (Option<EpgProgrammeDto>, Option<EpgProgrammeDto>) {
    let current = programmes.iter().find(|p| now_secs >= p.start_timestamp && now_secs < p.stop_timestamp).cloned();

    let next = current.as_ref().and_then(|cur| {
        programmes.iter().filter(|p| p.start_timestamp >= cur.stop_timestamp).min_by_key(|p| p.start_timestamp).cloned()
    });

    (current, next)
}

fn format_user_comment(user_comment: Option<String>) -> Option<String> {
    user_comment.and_then(|comment| {
        let trimmed = comment.trim();
        (!trimmed.is_empty()).then(|| format!("({trimmed})"))
    })
}

fn viewer_row(
    viewer: &StreamViewer,
    head_title: &str,
    columns: &[ViewerColumn],
    props: &StreamDisplayItemProps,
    translate: &YewI18n,
) -> Html {
    let stream = &viewer.stream;
    let on_menu = {
        let on_popup_click = props.on_popup_click.clone();
        let stream = Rc::clone(stream);
        Callback::from(move |event: MouseEvent| on_popup_click.emit((Rc::clone(&stream), event)))
    };
    let hide = props.stream_info.as_ref().map_or_else(StreamInfoFieldsSet::new, |cfg| cfg.get_flags());
    html! {
        <li key={stream.uid} class="tp__stream-display__viewer">
            { for columns.iter().map(|column| viewer_cell(*column, viewer, head_title, &on_menu, hide, translate)) }
        </li>
    }
}

/// Column headings over the viewer rows of a card.
fn viewer_headings(columns: &[ViewerColumn], translate: &YewI18n) -> Html {
    html! {
        <li class="tp__stream-display__viewer tp__stream-display__viewer--head" aria-hidden="true">
            { for columns.iter().map(|column| html! {
                <div class="tp__stream-display__cell">
                    if let Some(key) = column.label_key() {
                        <span>{translate.t(key)}</span>
                    }
                </div>
            })}
        </li>
    }
}

#[component]
pub fn StreamDisplayItem(props: &StreamDisplayItemProps) -> Html {
    let translate = use_translation();
    let stream = props.stream.clone();
    let chips = build_technical_chips(stream.channel.item_type, stream.channel.technical.as_ref());

    let switch_button_ref = use_node_ref();
    let on_switch_source_click = {
        let on_switch_click = props.on_switch_click.clone();
        let stream = stream.clone();
        let switch_button_ref = switch_button_ref.clone();
        Callback::from(move |_name: String| on_switch_click.emit((stream.clone(), switch_button_ref.clone())))
    };
    let on_play_click = {
        let on_play_click = props.on_play_click.clone();
        let stream = stream.clone();
        Callback::from(move |_name: String| on_play_click.emit(Rc::clone(&stream)))
    };

    let epg_channel_id = stream.channel.epg_channel_id.clone();
    let epg_target_id = stream.channel.target_id;
    let epg_reference_ts = stream.channel.epg_reference_ts;

    // EPG state: cached response + fetched timestamp
    let epg_data: UseStateHandle<Option<Rc<EpgData>>> = use_state(|| None);
    // Computed current/next for display
    let current_next: UseStateHandle<Option<(EpgProgrammeDto, Option<EpgProgrammeDto>)>> = use_state(|| None);
    // Refetch trigger: set to true when cache is stale, causes fetch effect to re-run
    let needs_refetch: UseStateHandle<bool> = use_state(|| false);

    // Fetch EPG when epg_channel_id is present or when needs_refetch is triggered
    let hide_properties = props.stream_info.as_ref().map_or_else(StreamInfoFieldsSet::new, |cfg| cfg.get_flags());
    // When EPG becomes hidden, clear stale UI state
    {
        let epg_data = epg_data.clone();
        let current_next = current_next.clone();
        use_effect_with(hide_properties, move |hide_props| {
            if hide_props.contains(StreamInfoFields::HideEpg) {
                clear_epg_display_state(&epg_data, &current_next, None);
            }
            || ()
        });
    }
    {
        let epg_channel_id = epg_channel_id.clone();
        let epg_data = epg_data.clone();
        let current_next = current_next.clone();
        let needs_refetch = needs_refetch.clone();
        let fetch_deps = epg_fetch_effect_deps(
            &epg_channel_id,
            Some(epg_target_id),
            *needs_refetch,
            epg_reference_ts,
            hide_properties,
        );
        use_effect_with(
            fetch_deps,
            move |(epg_channel_id, effect_target_id, force_refetch, effect_reference_ts, _hide_props)| {
                let Some(epg_channel_id) = epg_channel_id.clone() else {
                    clear_epg_display_state(&epg_data, &current_next, (*force_refetch).then_some(&needs_refetch));
                    return;
                };
                if hide_properties.contains(StreamInfoFields::HideEpg) {
                    return;
                }
                let force_refetch = *force_refetch;
                let effect_target_id = *effect_target_id;
                let effect_reference_ts = *effect_reference_ts;

                let epg_channel_id = epg_channel_id.clone();
                let epg_data = epg_data.clone();
                let current_next = current_next.clone();
                let needs_refetch = needs_refetch.clone();

                spawn_local(async move {
                    let now_secs = current_time_secs();
                    let now_i64 = effect_reference_ts.unwrap_or(now_secs as i64);
                    let reset_state = || {
                        clear_epg_display_state(&epg_data, &current_next, force_refetch.then_some(&needs_refetch));
                    };

                    // Check if cache is valid before fetching
                    if let Some(ref data) = *epg_data {
                        if !data.matches_request(&epg_channel_id, effect_target_id, effect_reference_ts) {
                            clear_epg_display_state(&epg_data, &current_next, None);
                        } else if !force_refetch && !data.is_stale(now_secs) {
                            return;
                        }
                    }

                    // Fetch fresh data
                    let service = PlaylistService::new();
                    if let Some(response) = service
                        .get_stream_epg(vec![StreamEpgItemRequest {
                            epg_channel_id: epg_channel_id.to_string(),
                            target_id: effect_target_id,
                            reference_ts: effect_reference_ts,
                        }])
                        .await
                    {
                        if let Some(entry) = response.entries.first() {
                            let (current, next) = compute_current_next(&entry.programmes, now_i64);
                            let new_data = Rc::new(EpgData {
                                channel_id: epg_channel_id.clone(),
                                target_id: effect_target_id,
                                epg_reference_ts: effect_reference_ts,
                                response,
                                fetched_at_secs: now_secs,
                            });
                            current_next.set(current.map(|cur| (cur, next)));
                            epg_data.set(Some(new_data));
                        } else {
                            reset_state();
                            return;
                        }
                    } else {
                        reset_state();
                        return;
                    }

                    if force_refetch {
                        needs_refetch.set(false);
                    }
                });
            },
        );
    }

    // Local tick: recompute current/next and detect staleness every 30 seconds
    {
        let interval_deps = epg_interval_effect_deps(
            &epg_channel_id,
            Some(epg_target_id),
            (*epg_data).as_ref(),
            epg_reference_ts,
            hide_properties.contains(StreamInfoFields::HideEpg),
        );
        let epg_data = epg_data.clone();
        let current_next = current_next.clone();
        let needs_refetch = needs_refetch.clone();
        use_effect_with(interval_deps, move |(epg_channel_id, effect_target_id, _, effect_reference_ts, hide_epg)| {
            if *hide_epg {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let effect_target_id = *effect_target_id;
            let effect_reference_ts = *effect_reference_ts;
            epg_channel_id.as_ref().map_or_else(
                || {
                    clear_epg_display_state(&epg_data, &current_next, Some(&needs_refetch));
                    Box::new(|| ()) as Box<dyn FnOnce()>
                },
                |channel_id| {
                    let epg_data = epg_data.clone();
                    let current_next = current_next.clone();
                    let needs_refetch = needs_refetch.clone();
                    let channel_id = channel_id.clone();

                    let interval = gloo_timers::callback::Interval::new(30_000, move || {
                        let epg_data = epg_data.clone();
                        let current_next = current_next.clone();
                        let needs_refetch = needs_refetch.clone();

                        let now_secs = current_time_secs();

                        if let Some(data) = (*epg_data).as_ref() {
                            if !data.matches_request(&channel_id, effect_target_id, effect_reference_ts) {
                                current_next.set(None);
                                epg_data.set(None);
                                needs_refetch.set(true);
                                return;
                            }
                        }

                        // Check if cache is stale and needs refetch
                        if let Some(data) = (*epg_data).as_ref() {
                            if data.is_stale(now_secs) {
                                needs_refetch.set(true);
                                return;
                            }
                        }

                        // Recompute current/next from cached data
                        if let Some(data) = (*epg_data).as_ref() {
                            if let Some(entry) = data.response.entries.first() {
                                let now_i64 = effect_reference_ts.unwrap_or(now_secs as i64);
                                let (current, next) = compute_current_next(&entry.programmes, now_i64);
                                // Only show current if one is active; clears stale state otherwise
                                current_next.set(current.map(|cur| (cur, next)));
                            } else {
                                current_next.set(None);
                            }
                        }
                    });
                    Box::new(move || drop(interval)) as Box<dyn FnOnce()>
                },
            )
        });
    }

    let columns = viewer_columns(hide_properties, props.metrics_enabled);
    let viewer_count = props.viewers.len();
    let viewers_label = if viewer_count == 1 {
        translate.t("LABEL.STREAM_ONE_CLIENT")
    } else {
        t_fmt(&translate, "LABEL.STREAM_CLIENTS", &[("count", &viewer_count.to_string())])
    };
    let show_group = !hide_properties.contains(StreamInfoFields::HideGroup);
    let show_shared = !hide_properties.contains(StreamInfoFields::HideShared) && stream.channel.shared;
    let has_meta = show_group || show_shared || !chips.is_empty();

    html! {
        <article class="tp__stream-display__item">
            <div class="tp__stream-display__item-head">
                <div class="tp__stream-display__title-row">
                    <span class="tp__stream-display__channel-icon" aria-hidden="true">
                        <AppIcon name={cluster_icon(stream.channel.item_type)} />
                    </span>
                    <div class="tp__stream-display__title-block">
                        <div class="tp__stream-display__title">{stream.channel.title.to_string()}</div>
                        <div class="tp__stream-display__subtitle">
                            <span class="tp__stream-display__provider">{stream.provider.clone()}</span>
                        </div>
                        if stream.member_info.is_some() || props.show_switch_source {
                            <div class="tp__stream-display__member-line">
                                if let Some(member) = stream.member_info.as_ref() {
                                    <>
                                        <span class="tp__stream-display__member-label">{translate.t("LABEL.ACTIVE_MEMBER")}{": "}</span>
                                        <span class="tp__stream-display__member-value">{format!("{} ({}) \u{2022} {}", member.title, member.input_name, member.provider)}</span>
                                    </>
                                }
                                if props.show_switch_source {
                                    <TextButton
                                        name="switch-source"
                                        title={translate.t("LABEL.SWITCH_SOURCE")}
                                        class="tp__stream-display__switch-source"
                                        onclick={on_switch_source_click.clone()}
                                        button_ref={Some(switch_button_ref.clone())}
                                        aria_haspopup={Some("menu")}
                                    />
                                }
                            </div>
                        }
                        if let Some((current, next_opt)) = visible_epg_programmes(
                            epg_channel_id.as_deref(),
                            hide_properties.contains(StreamInfoFields::HideEpg),
                            (*current_next).as_ref(),
                        ) {
                            <div class="tp__stream-display__epg">
                                <span class="tp__stream-display__epg-now">
                                    <span class="tp__stream-display__epg-time">{only_time(current.start_timestamp)}</span>
                                    {" "}
                                    <span class="tp__stream-display__epg-title">{&current.title}</span>
                                </span>
                                if let Some(next) = next_opt.as_ref() {
                                    <span class="tp__stream-display__epg-next">
                                        <span class="tp__stream-display__epg-separator">{" \u{21a6} "}</span>
                                        <span class="tp__stream-display__epg-time">{only_time(next.start_timestamp)}</span>
                                        {" "}
                                        <span class="tp__stream-display__epg-title">{&next.title}</span>
                                    </span>
                                }
                            </div>
                        }
                    </div>
                </div>
                <div class="tp__stream-display__head-meta">
                    <Chip
                        label={render_cluster(&stream.channel)}
                        class={Some("tp__stream-display__chip tp__stream-display__chip--live")}
                    />
                    <Chip
                        label={viewers_label}
                        class={Some("tp__stream-display__chip")}
                    />
                    if props.show_play {
                        <TextButton
                            name="play-preview"
                            icon="Play"
                            title={translate.t("LABEL.WEB_PLAYER_PLAY")}
                            class="tp__stream-display__play"
                            onclick={on_play_click.clone()}
                        />
                    }
                </div>
            </div>
            if has_meta {
                <div class="tp__stream-display__meta">
                    if show_group {
                        <span class="tp__stream-display__meta-item">
                            <span class="tp__stream-display__meta-label">{translate.t("LABEL.GROUP")}</span>
                            <span class="tp__stream-display__meta-value">{stream.channel.group.to_string()}</span>
                        </span>
                    }
                    if show_shared {
                        <Chip label={translate.t("LABEL.SHARED")} class={Some("tp__stream-display__chip")} />
                    }
                    { for chips.into_iter().map(|(label, chip_class)| html! {
                        <Chip label={label} class={Some(format!("tp__stream-display__chip {chip_class}"))} />
                    })}
                </div>
            }
            <ul class="tp__stream-display__viewers">
                {viewer_headings(&columns, &translate)}
                { for props.viewers.iter().map(|viewer| viewer_row(viewer, &stream.channel.title, &columns, props, &translate)) }
            </ul>
        </article>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_programme(title: &str, start: i64, stop: i64) -> EpgProgrammeDto {
        EpgProgrammeDto {
            start_timestamp: start,
            stop_timestamp: stop,
            start: format!("{:02}:{:02}", start / 3600, (start % 3600) / 60),
            stop: format!("{:02}:{:02}", stop / 3600, (stop % 3600) / 60),
            title: title.to_string(),
        }
    }

    #[test]
    fn test_compute_current_next_finds_current_and_next() {
        let programmes = vec![
            make_programme("Show A", 100, 200),
            make_programme("Show B", 200, 300),
            make_programme("Show C", 300, 400),
        ];

        let (current, next) = compute_current_next(&programmes, 150);
        assert_eq!(current.as_ref().map(|p| p.title.as_str()), Some("Show A"));
        assert_eq!(next.as_ref().map(|p| p.title.as_str()), Some("Show B"));
    }

    #[test]
    fn test_compute_current_next_at_boundary_becomes_next() {
        let programmes = vec![make_programme("Show A", 100, 200), make_programme("Show B", 200, 300)];

        let (current, next) = compute_current_next(&programmes, 200);
        assert_eq!(current.as_ref().map(|p| p.title.as_str()), Some("Show B"));
        assert!(next.is_none());
    }

    #[test]
    fn test_compute_current_next_empty_programmes() {
        let (current, next) = compute_current_next(&[], 100);
        assert!(current.is_none());
        assert!(next.is_none());
    }

    #[test]
    fn test_compute_current_next_no_programme_running() {
        let programmes = vec![make_programme("Show A", 100, 200)];
        let (current, next) = compute_current_next(&programmes, 50);
        assert!(current.is_none());
        assert!(next.is_none());
    }

    #[test]
    fn test_compute_current_next_last_programme_no_next() {
        let programmes = vec![make_programme("Show A", 100, 200), make_programme("Show B", 200, 300)];

        let (current, next) = compute_current_next(&programmes, 250);
        assert_eq!(current.as_ref().map(|p| p.title.as_str()), Some("Show B"));
        assert!(next.is_none());
    }

    #[test]
    fn test_compute_current_next_picks_earliest_future_programme_when_unsorted() {
        let programmes = vec![
            make_programme("Late Show", 400, 500),
            make_programme("Current Show", 100, 200),
            make_programme("Next Show", 200, 300),
        ];

        let (current, next) = compute_current_next(&programmes, 150);
        assert_eq!(current.as_ref().map(|p| p.title.as_str()), Some("Current Show"));
        assert_eq!(next.as_ref().map(|p| p.title.as_str()), Some("Next Show"));
    }

    #[test]
    fn test_epg_data_is_stale() {
        let data = EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: None,
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 100,
        };
        assert!(!data.is_stale(100));
        assert!(!data.is_stale(3600));
        assert!(data.is_stale(25300));
    }

    #[test]
    fn test_epg_data_matches_request() {
        let data = EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: Some(1_700_000_000),
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 100,
        };

        assert!(data.matches_request(&std::sync::Arc::<str>::from("channel-1"), Some(7), Some(1_700_000_000)));
        assert!(!data.matches_request(&std::sync::Arc::<str>::from("channel-1"), Some(8), Some(1_700_000_000)));
        assert!(!data.matches_request(&std::sync::Arc::<str>::from("channel-1"), Some(7), Some(1_700_000_600)));
        assert!(!data.matches_request(&std::sync::Arc::<str>::from("channel-2"), Some(7), Some(1_700_000_000)));
    }

    #[test]
    fn test_format_user_comment_trims_and_skips_empty_values() {
        assert_eq!(format_user_comment(None), None);
        assert_eq!(format_user_comment(Some("   ".to_string())), None);
        assert_eq!(format_user_comment(Some(" comment ".to_string())), Some("(comment)".to_string()));
    }

    #[test]
    fn test_epg_interval_effect_deps_change_when_epg_data_changes() {
        let channel_id = Some(std::sync::Arc::<str>::from("channel-1"));
        let first = Rc::new(EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: None,
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 100,
        });
        let second = Rc::new(EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: None,
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 200,
        });

        let first_deps = epg_interval_effect_deps(&channel_id, Some(7), Some(&first), None, false);
        let second_deps = epg_interval_effect_deps(&channel_id, Some(7), Some(&second), None, false);

        assert_ne!(first_deps, second_deps);
        assert_eq!(first_deps.1, Some(7));
        assert_eq!(second_deps.1, Some(7));
        assert_eq!(first_deps.2, Some(100));
        assert_eq!(second_deps.2, Some(200));
        assert_eq!(first_deps.3, None);
        assert_eq!(second_deps.3, None);
        assert!(!first_deps.4);
        assert!(!second_deps.4);
    }

    #[test]
    fn test_epg_fetch_effect_deps_change_when_reference_changes() {
        let channel_id = Some(std::sync::Arc::<str>::from("channel-1"));

        let first_deps =
            epg_fetch_effect_deps(&channel_id, Some(7), false, Some(1_700_000_000), StreamInfoFieldsSet::new());
        let second_deps =
            epg_fetch_effect_deps(&channel_id, Some(7), false, Some(1_700_000_600), StreamInfoFieldsSet::new());

        assert_ne!(first_deps, second_deps);
        assert_eq!(first_deps.1, Some(7));
        assert_eq!(second_deps.1, Some(7));
        assert_eq!(first_deps.3, Some(1_700_000_000));
        assert_eq!(second_deps.3, Some(1_700_000_600));
    }

    #[test]
    fn test_epg_interval_effect_deps_change_when_reference_changes() {
        let channel_id = Some(std::sync::Arc::<str>::from("channel-1"));
        let data = Rc::new(EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: Some(1_700_000_000),
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 100,
        });

        let first_deps = epg_interval_effect_deps(&channel_id, Some(7), Some(&data), Some(1_700_000_000), false);
        let second_deps = epg_interval_effect_deps(&channel_id, Some(7), Some(&data), Some(1_700_000_600), false);

        assert_ne!(first_deps, second_deps);
        assert_eq!(first_deps.1, Some(7));
        assert_eq!(second_deps.1, Some(7));
        assert_eq!(first_deps.3, Some(1_700_000_000));
        assert_eq!(second_deps.3, Some(1_700_000_600));
    }

    #[test]
    fn test_epg_effect_deps_change_when_target_changes() {
        let channel_id = Some(std::sync::Arc::<str>::from("channel-1"));
        let data = Rc::new(EpgData {
            channel_id: std::sync::Arc::<str>::from("channel-1"),
            target_id: Some(7),
            epg_reference_ts: Some(1_700_000_000),
            response: StreamEpgResponse { entries: vec![] },
            fetched_at_secs: 100,
        });

        let first_fetch =
            epg_fetch_effect_deps(&channel_id, Some(7), false, Some(1_700_000_000), StreamInfoFieldsSet::new());
        let second_fetch =
            epg_fetch_effect_deps(&channel_id, Some(8), false, Some(1_700_000_000), StreamInfoFieldsSet::new());
        let first_interval = epg_interval_effect_deps(&channel_id, Some(7), Some(&data), Some(1_700_000_000), false);
        let second_interval = epg_interval_effect_deps(&channel_id, Some(8), Some(&data), Some(1_700_000_000), false);

        assert_ne!(first_fetch, second_fetch);
        assert_ne!(first_interval, second_interval);
    }

    #[test]
    fn test_visible_epg_programmes_clears_when_viewer_has_no_epg_id() {
        fn titles(res: Option<&(EpgProgrammeDto, Option<EpgProgrammeDto>)>) -> Option<(&str, Option<&str>)> {
            res.map(|(cur, next)| (cur.title.as_str(), next.as_ref().map(|p| p.title.as_str())))
        }
        let stale = (make_programme("Show A", 100, 200), Some(make_programme("Show B", 200, 300)));

        assert_eq!(
            titles(visible_epg_programmes(Some("channel-1"), false, Some(&stale))),
            Some(("Show A", Some("Show B")))
        );
        assert_eq!(titles(visible_epg_programmes(None, false, Some(&stale))), None);
        assert_eq!(titles(visible_epg_programmes(Some("channel-1"), true, Some(&stale))), None);
    }
}
