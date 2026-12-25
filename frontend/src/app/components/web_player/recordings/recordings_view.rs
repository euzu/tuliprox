use super::{
    super::{
        home::is_forbidden_error,
        progress::{format_playback_time, PROGRESS_LIST_LIMIT},
        titles::{search_query_from_request, PlayRequest, RequestGuard},
        WebProgressGate,
    },
    model::{
        channel_label, display_ts, duration_secs, format_duration, headline, merge_tasks, partition_recordings,
        recording_play_request, recording_progress_percent, recording_progress_state, recording_resume_secs,
        size_bytes, RecordingFilter, RecordingProgressState, RecordingSections, SnapshotGuard,
    },
};
use crate::{
    app::components::{
        AppIcon, DropDownOption, DropDownSelection, LoadingIndicator, NoContent, Search, Select, TextButton,
    },
    hooks::use_service_context,
    i18n::{use_active_locale, use_translation, YewI18n},
    model::EventMessage,
    services::WebProgressService,
    utils::format_bytes,
};
use shared::model::{ProtocolMessage, RecordingTaskDto, SearchRequest, WatchProgressDto, WatchProgressKind};
use std::{collections::HashMap, rc::Rc};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;
use yew::{platform::spawn_local, prelude::*};

#[derive(Properties, Clone, PartialEq)]
pub struct RecordingsViewProps {
    pub on_play: Callback<PlayRequest>,
    /// A playing title lies over this page.
    #[prop_or_default]
    pub covered: bool,
    #[prop_or_default]
    pub refresh_tick: u64,
}

/// Date and time in the active language. Outside the browser there is no
/// locale machinery, so the plain local form is used.
#[allow(clippy::cast_precision_loss)]
fn format_recording_datetime(ts: i64, locale: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let millis = ts.saturating_mul(1000) as f64;
        let locale = if locale.is_empty() { "default" } else { locale };
        js_sys::Date::new(&JsValue::from_f64(millis)).to_locale_string(locale, &JsValue::UNDEFINED).into()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = locale;
        shared::utils::unix_ts_to_str(ts).unwrap_or_default()
    }
}

#[derive(Properties, Clone)]
struct RecordingCardProps {
    item: Rc<RecordingTaskDto>,
    running: bool,
    locale: String,
    progress: Option<Rc<WatchProgressDto>>,
    progress_state: RecordingProgressState,
    on_play: Callback<PlayRequest>,
}

impl PartialEq for RecordingCardProps {
    fn eq(&self, other: &Self) -> bool {
        let same_progress = match (&self.progress, &other.progress) {
            (None, None) => true,
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            _ => false,
        };
        Rc::ptr_eq(&self.item, &other.item)
            && self.running == other.running
            && self.locale == other.locale
            && same_progress
            && self.progress_state == other.progress_state
            && self.on_play == other.on_play
    }
}

#[component]
fn RecordingCard(props: &RecordingCardProps) -> Html {
    let translate = use_translation();
    let item = &props.item;
    let title = headline(item);
    let channel = channel_label(item);
    let date = display_ts(item).map(|ts| format_recording_datetime(ts, &props.locale));
    let duration = duration_secs(item).map(format_duration);
    let size = format_bytes(size_bytes(item));

    let progress_percent = props.progress.as_deref().and_then(recording_progress_percent);
    let resume_secs = recording_resume_secs(props.progress.as_deref(), props.progress_state);
    let resume_pos = resume_secs.filter(|pos| *pos > 0);
    let play_onclick = {
        let on_play = props.on_play.clone();
        let item = Rc::clone(item);
        let progress = props.progress.clone();
        let progress_state = props.progress_state;
        Callback::from(move |_: String| {
            on_play.emit(recording_play_request(&item, progress.as_deref(), progress_state, false));
        })
    };
    let beginning_onclick = {
        let on_play = props.on_play.clone();
        let item = Rc::clone(item);
        let progress = props.progress.clone();
        let progress_state = props.progress_state;
        Callback::from(move |_: String| {
            on_play.emit(recording_play_request(&item, progress.as_deref(), progress_state, true));
        })
    };
    let play_label = match resume_pos {
        Some(pos) => translate.t("LABEL.WEB_PLAYER_RESUME_FROM").replace("{time}", &format_playback_time(pos)),
        None => translate.t("LABEL.WEB_PLAYER_PLAY"),
    };
    let beginning_label = translate.t("LABEL.WEB_PLAYER_PLAY_FROM_BEGINNING");

    html! {
        <div class={classes!("tp__web-player-recordings__card", props.running.then_some("tp__web-player-recordings__card--running"))}>
            <span class="tp__web-titles__card-caption">
                <span class="tp__web-titles__card-title">{ &title }</span>
                if props.running {
                    <span class="tp__web-player-recordings__badge">
                        <AppIcon name="Record" />
                        <span>{ translate.t("LABEL.WEB_PLAYER_RECORDING_RUNNING") }</span>
                    </span>
                }
                <span class="tp__web-player-recordings__meta">
                    if let Some(channel) = channel {
                        <span>{ channel }</span>
                    }
                    if let Some(date) = date {
                        <span>{ date }</span>
                    }
                    if let Some(duration) = duration {
                        <span>{ duration }</span>
                    }
                    <span>{ size }</span>
                </span>
            </span>
            if let Some(percent) = progress_percent {
                <div class="tp__web-player-recordings__progress" aria-hidden="true">
                    <div class="tp__web-player-recordings__progress-fill" style={format!("width:{percent}%")} />
                </div>
            }
            if !props.running {
                <div class="tp__web-player-recordings__actions">
                    <TextButton
                        class="primary"
                        name={format!("play-{}", item.id)}
                        icon="Play"
                        title={play_label.clone()}
                        aria_label={Some(format!("{play_label}: {title}"))}
                        onclick={play_onclick}
                    />
                    if resume_pos.is_some() {
                        <TextButton
                            name={format!("play-beginning-{}", item.id)}
                            icon="Refresh"
                            title={beginning_label.clone()}
                            aria_label={Some(format!("{beginning_label}: {title}"))}
                            onclick={beginning_onclick}
                        />
                    }
                </div>
            }
        </div>
    }
}

fn render_card_grid(
    items: &Rc<Vec<Rc<RecordingTaskDto>>>,
    running: bool,
    locale: &str,
    progress: &Rc<HashMap<u32, Rc<WatchProgressDto>>>,
    progress_state: RecordingProgressState,
    on_play: &Callback<PlayRequest>,
) -> Html {
    html! {
        <div class="tp__web-player-recordings__grid">
            { for items.iter().map(|item| html! {
                <RecordingCard
                    key={item.id.clone()}
                    item={Rc::clone(item)}
                    {running}
                    locale={locale.to_string()}
                    progress={item.vod_id.and_then(|id| progress.get(&id)).cloned()}
                    {progress_state}
                    on_play={on_play.clone()}
                />
            }) }
        </div>
    }
}

fn render_group(
    heading: String,
    items: &Rc<Vec<Rc<RecordingTaskDto>>>,
    running: bool,
    locale: &str,
    progress: &Rc<HashMap<u32, Rc<WatchProgressDto>>>,
    progress_state: RecordingProgressState,
    on_play: &Callback<PlayRequest>,
) -> Html {
    html! {
        <section class="tp__web-player-recordings__group">
            <h3 class="tp__web-player-recordings__group-heading">{ heading }</h3>
            { render_card_grid(items, running, locale, progress, progress_state, on_play) }
        </section>
    }
}

struct RecordingsBody {
    translate: YewI18n,
    loaded: bool,
    failed: bool,
    sections: RecordingSections,
    narrowed: bool,
    locale: String,
    progress: Rc<HashMap<u32, Rc<WatchProgressDto>>>,
    progress_state: RecordingProgressState,
    on_play: Callback<PlayRequest>,
    on_retry: Callback<()>,
}

fn render_body(body: &RecordingsBody) -> Html {
    if !body.loaded && !body.failed {
        return html! {
            <div class="tp__web-player-recordings__status">
                <LoadingIndicator loading={true} />
            </div>
        };
    }
    if !body.loaded {
        return html! {
            <div class="tp__web-player-recordings__status">
                <NoContent
                    icon="Error"
                    text={body.translate.t("LABEL.WEB_PLAYER_RECORDINGS_LOAD_FAILED")}
                    action_label={body.translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    onaction={Some(body.on_retry.clone())}
                />
            </div>
        };
    }
    if body.sections.is_empty() {
        let text = if body.narrowed {
            body.translate.t("LABEL.WEB_PLAYER_RECORDINGS_SEARCH_EMPTY")
        } else {
            body.translate.t("LABEL.WEB_PLAYER_RECORDINGS_EMPTY")
        };
        return html! {
            <div class="tp__web-player-recordings__status">
                <NoContent icon="Record" {text} />
            </div>
        };
    }

    let has_running = !body.sections.running.is_empty();
    html! {
        <>
            if has_running {
                { render_group(
                    body.translate.t("LABEL.WEB_PLAYER_RECORDING_RUNNING"),
                    &body.sections.running,
                    true,
                    &body.locale,
                    &body.progress,
                    body.progress_state,
                    &body.on_play,
                ) }
            }
            if !body.sections.finished.is_empty() {
                if has_running {
                    { render_group(
                        body.translate.t("LABEL.RECORDING_COMPLETED"),
                        &body.sections.finished,
                        false,
                        &body.locale,
                        &body.progress,
                        body.progress_state,
                        &body.on_play,
                    ) }
                } else {
                    // The page heading above already names these.
                    { render_card_grid(
                        &body.sections.finished,
                        false,
                        &body.locale,
                        &body.progress,
                        body.progress_state,
                        &body.on_play,
                    ) }
                }
            }
        </>
    }
}

fn filter_options(translate: &YewI18n, active: RecordingFilter) -> Rc<Vec<DropDownOption>> {
    let option = |filter: RecordingFilter, label_key: &str| {
        DropDownOption::new(filter.id(), Html::from(translate.t(label_key)), filter == active)
    };
    Rc::new(vec![
        option(RecordingFilter::All, "LABEL.ALL"),
        option(RecordingFilter::Movies, "LABEL.WEB_PLAYER_MOVIES"),
        option(RecordingFilter::Series, "LABEL.WEB_PLAYER_SERIES"),
    ])
}

pub(crate) struct RecordingsFeed {
    pub(crate) tasks: Option<Rc<Vec<Rc<RecordingTaskDto>>>>,
    pub(crate) version: u64,
    pub(crate) failed: bool,
    /// The server refused the recordings: the feature is off or the user
    /// may not read recordings. Callers hide the list instead of failing it.
    pub(crate) unavailable: bool,
    pub(crate) on_retry: Callback<()>,
}

/// The snapshot feed: subscribes once, asks for a fresh snapshot on mount,
/// on reconnect and whenever the refresh tick moves, and drops answers
/// older than the newest revision seen.
#[hook]
pub(crate) fn use_recordings_feed(
    services: &Rc<crate::hooks::Services>,
    refresh_tick: u64,
    covered: bool,
) -> RecordingsFeed {
    let tasks = use_state(|| None::<Rc<Vec<Rc<RecordingTaskDto>>>>);
    // Newest list, for the subscription that lives longer than the render it was made in.
    let latest = use_mut_ref(|| (0u64, Rc::new(Vec::<Rc<RecordingTaskDto>>::new())));
    let failed = use_state(|| false);
    let unavailable = use_state(|| false);
    let guard = use_mut_ref(SnapshotGuard::new);

    {
        let tasks = tasks.clone();
        let latest = Rc::clone(&latest);
        let failed = failed.clone();
        let unavailable = unavailable.clone();
        let guard = guard.clone();
        let (websocket, auth) = (Rc::clone(&services.websocket), Rc::clone(&services.auth));
        let event = Rc::clone(&services.event);
        use_effect_with((), move |()| {
            let reconnect_guard = Rc::clone(&guard);
            auth.show_recordings();
            websocket.connect_ws_with_backoff();
            let request_snapshot = {
                let websocket = Rc::clone(&websocket);
                Rc::new(move || {
                    let _ = websocket.send_message(ProtocolMessage::RecordingSnapshotRequest);
                })
            };
            let sub_id = event.subscribe(move |msg| match msg {
                EventMessage::RecordingSnapshot { revision, available, tasks: incoming, .. } => {
                    if !available {
                        unavailable.set(true);
                        failed.set(true);
                        return;
                    }
                    if !guard.borrow_mut().accept(revision) {
                        return;
                    }
                    unavailable.set(false);
                    failed.set(false);
                    let mut latest = latest.borrow_mut();
                    latest.1 = Rc::new(merge_tasks(&latest.1, &incoming));
                    latest.0 = latest.0.wrapping_add(1);
                    tasks.set(Some(Rc::clone(&latest.1)));
                }
                EventMessage::RecordingUnavailable { .. } => {
                    unavailable.set(true);
                    failed.set(true);
                }
                EventMessage::WebSocketStatus(true) => {
                    // A restarted server counts its revisions anew.
                    reconnect_guard.borrow_mut().reset();
                    request_snapshot();
                }
                // Without a list there is nothing to show until the connection is back.
                EventMessage::WebSocketStatus(false) if latest.borrow().0 == 0 => failed.set(true),
                _ => {}
            });
            move || event.unsubscribe(sub_id)
        });
    }

    {
        let websocket = Rc::clone(&services.websocket);
        let guard = guard.clone();
        let failed = failed.clone();
        let unavailable = unavailable.clone();
        use_effect_with((refresh_tick, covered), move |(_, covered)| {
            if !*covered {
                guard.borrow_mut().reset();
                failed.set(false);
                unavailable.set(false);
                let _ = websocket.send_message(ProtocolMessage::RecordingSnapshotRequest);
            }
            || ()
        });
    }

    let on_retry = {
        let websocket = Rc::clone(&services.websocket);
        let guard = guard.clone();
        let failed = failed.clone();
        let unavailable = unavailable.clone();
        use_callback((), move |(), ()| {
            guard.borrow_mut().reset();
            failed.set(false);
            unavailable.set(false);
            let _ = websocket.send_message(ProtocolMessage::RecordingSnapshotRequest);
        })
    };

    let version = latest.borrow().0;
    RecordingsFeed { tasks: (*tasks).clone(), version, failed: *failed, unavailable: *unavailable, on_retry }
}

pub(crate) struct RecordingProgress {
    pub(crate) positions: Rc<HashMap<u32, Rc<WatchProgressDto>>>,
    pub(crate) state: RecordingProgressState,
}

/// Loads every recording position in one request on mount, on a refresh tick
/// and whenever a playing recording closes (`covered` back to false). The
/// last save of the closed recording lands first; late answers are dropped.
#[hook]
pub(crate) fn use_recording_progress(
    covered: bool,
    refresh_tick: u64,
    service: Rc<WebProgressService>,
    gate: WebProgressGate,
) -> RecordingProgress {
    let positions = use_state(|| Rc::new(HashMap::<u32, Rc<WatchProgressDto>>::new()));
    let state = use_state(|| RecordingProgressState::Loading);
    let guard = use_mut_ref(RequestGuard::new);

    {
        let (positions_h, state_h) = (positions.clone(), state.clone());
        let guard = guard.clone();
        use_effect_with((covered, refresh_tick), move |(covered, _)| {
            let generation = guard.borrow_mut().begin();
            if *covered {
                // What plays now changes its position.
                positions_h.set(Rc::new(HashMap::new()));
                state_h.set(RecordingProgressState::Loading);
            } else {
                let (guard, gate, service) = (guard.clone(), gate.clone(), Rc::clone(&service));
                let (positions_h, state_h) = (positions_h.clone(), state_h.clone());
                spawn_local(async move {
                    // Until then the player asks for the position itself.
                    gate.when_saves_done().await;
                    if !guard.borrow().is_current(generation) {
                        return;
                    }
                    if gate.is_forbidden() {
                        positions_h.set(Rc::new(HashMap::new()));
                        state_h.set(RecordingProgressState::Complete);
                        return;
                    }
                    match service.list(Some(WatchProgressKind::Recording), PROGRESS_LIST_LIMIT).await {
                        Ok(items) => {
                            if !guard.borrow().is_current(generation) {
                                return;
                            }
                            let next_state = recording_progress_state(items.len());
                            let map =
                                items.into_iter().map(|item| (item.item_id, Rc::new(item))).collect::<HashMap<_, _>>();
                            positions_h.set(Rc::new(map));
                            state_h.set(next_state);
                        }
                        Err(err) => {
                            if !guard.borrow().is_current(generation) {
                                return;
                            }
                            if is_forbidden_error(&err) {
                                gate.mark_forbidden();
                                positions_h.set(Rc::new(HashMap::new()));
                                state_h.set(RecordingProgressState::Complete);
                            }
                        }
                    }
                });
            }
            || ()
        });
    }

    RecordingProgress { positions: (*positions).clone(), state: *state }
}

/// The signed-in user's own recordings: running ones on top, finished ones
/// below, newest first. The list comes from the recording snapshot; playing
/// a finished recording is handed to the owner through `on_play`.
#[component]
pub fn RecordingsView(props: &RecordingsViewProps) -> Html {
    let translate = use_translation();
    let locale = use_active_locale();
    let services = use_service_context();
    let feed = use_recordings_feed(&services, props.refresh_tick, props.covered);
    let progress_service = use_memo((), |()| Rc::new(WebProgressService::new()));
    let fallback_gate = use_memo((), |()| WebProgressGate::default());
    let progress_gate = use_context::<WebProgressGate>().unwrap_or_else(|| (*fallback_gate).clone());
    let progress =
        use_recording_progress(props.covered, props.refresh_tick, Rc::clone(&progress_service), progress_gate);
    let search_query = use_state(|| None::<String>);
    let filter = use_state(RecordingFilter::default);

    let search_query_ref = use_mut_ref(|| None::<String>);
    *search_query_ref.borrow_mut() = (*search_query).clone();
    let on_search = {
        let set_query = search_query.clone();
        let current = search_query_ref.clone();
        use_callback((), move |request: SearchRequest, ()| {
            let next = search_query_from_request(&request);
            if *current.borrow() != next {
                set_query.set(next);
            }
        })
    };

    let filter_ref = use_mut_ref(|| RecordingFilter::All);
    *filter_ref.borrow_mut() = *filter;
    let on_filter = {
        let set_filter = filter.clone();
        let current = filter_ref.clone();
        use_callback((), move |(id, _selection): (String, DropDownSelection), ()| {
            if let Some(next) = RecordingFilter::from_id(&id) {
                if *current.borrow() != next {
                    set_filter.set(next);
                }
            }
        })
    };

    let sections = {
        let tasks = feed.tasks.clone();
        use_memo((feed.version, *filter, (*search_query).clone()), move |(_, filter, query)| {
            let query = query.as_deref().unwrap_or_default();
            match &tasks {
                Some(items) => partition_recordings(items, *filter, query),
                None => RecordingSections::default(),
            }
        })
    };

    let body = RecordingsBody {
        translate: translate.clone(),
        loaded: feed.tasks.is_some(),
        failed: feed.failed,
        sections: (*sections).clone(),
        narrowed: search_query.is_some() || *filter != RecordingFilter::All,
        locale: locale.code.clone(),
        progress: Rc::clone(&progress.positions),
        progress_state: progress.state,
        on_play: props.on_play.clone(),
        on_retry: feed.on_retry.clone(),
    };

    html! {
        <div class="tp__web-player-recordings">
            <div class="tp__web-player-recordings__toolbar">
                <h2 class="tp__web-player-recordings__heading">{ translate.t("LABEL.WEB_PLAYER_RECORDINGS") }</h2>
                <div class="tp__web-player-recordings__search">
                    <Search min_length={1} regex={false} onsearch={Some(on_search.clone())} />
                </div>
                <div class="tp__web-player-recordings__filter">
                    <Select
                        name="web-player-recordings-filter"
                        aria_label={Some(translate.t("LABEL.TYPE"))}
                        options={filter_options(&translate, *filter)}
                        on_select={on_filter.clone()}
                    />
                </div>
            </div>
            <div class="tp__web-player-recordings__scroll">
                { render_body(&body) }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{
        RecordingAllowedActions, RecordingKind, RecordingVisibility, TaskPriorityDto, TransferStatusDto,
    };

    fn sample(id: &str) -> RecordingTaskDto {
        RecordingTaskDto {
            id: id.to_string(),
            title: format!("Title {id}"),
            kind: RecordingKind::Vod,
            priority: TaskPriorityDto::Normal,
            status: TransferStatusDto::Completed,
            retry_attempts: 0,
            transferred_bytes: 10,
            total_bytes: None,
            next_retry_at: None,
            error: None,
            restart_from_beginning_required: false,
            owner_id: None,
            visibility: RecordingVisibility::Private,
            channel_id: None,
            channel_name: None,
            program_title: None,
            program_start: None,
            program_end: None,
            scheduled_start: None,
            scheduled_end: None,
            pre_roll_secs: 0,
            post_roll_secs: 0,
            completed_at: Some(100),
            filename: None,
            vod_id: None,
            epg: None,
            rule_id: None,
            occurrence_key: None,
            allowed_actions: RecordingAllowedActions::default(),
        }
    }

    fn card(
        item: Rc<RecordingTaskDto>,
        running: bool,
        locale: &str,
        on_play: Callback<PlayRequest>,
    ) -> RecordingCardProps {
        RecordingCardProps {
            item,
            running,
            locale: locale.to_string(),
            progress: None,
            progress_state: RecordingProgressState::Loading,
            on_play,
        }
    }

    #[test]
    fn card_props_compare_item_by_pointer_and_check_flags() {
        let shared = Rc::new(sample("one"));
        let noop = Callback::noop();
        let base = card(Rc::clone(&shared), false, "en", noop.clone());
        assert!(base == card(Rc::clone(&shared), false, "en", noop.clone()));

        // Equal payload behind a separate Rc must not compare equal.
        let other_rc = card(Rc::new(sample("one")), false, "en", noop.clone());
        assert!(base != other_rc);
        assert!(base != card(Rc::clone(&shared), true, "en", noop.clone()));
        assert!(base != card(Rc::clone(&shared), false, "de", noop.clone()));
        assert!(base != card(Rc::clone(&shared), false, "en", Callback::from(|_| ())));

        let mut with_progress = card(Rc::clone(&shared), false, "en", noop);
        with_progress.progress_state = RecordingProgressState::Complete;
        assert!(base != with_progress);
    }
}
