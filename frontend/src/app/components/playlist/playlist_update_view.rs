use crate::{
    app::{
        components::{job_rejected_message, InputUpdateCard, PageHeader, TextButton},
        ConfigContext,
    },
    error::Error,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    model::{
        build_input_update_card_models, build_input_update_run_views, format_relative_time, playlist_update_bulk_scope,
        playlist_update_sources, relative_time, EventMessage, PlaylistUpdateAcceptedScope,
        PlaylistUpdateCardStatusAction, PlaylistUpdateCardStatuses, UiTargetAnalyticsEntry, ViewType,
    },
    services::WebSocketConnectionContext,
    utils::set_location_hash,
};
use gloo_timers::callback::Interval;
use log::warn;
use shared::{
    model::{
        permission::Permission, ConfigType, InputRefreshPolicy, InputUpdateCapabilities, JobRejectedDto,
        LibraryScanProgressEvent, LibraryScanSummaryStatus, LibraryStatus, OperationRunAccepted, PlaylistUpdateRunId,
        PlaylistUpdateStatusDto, PlaylistUpdateViewSnapshotDto,
    },
    utils::current_time_secs,
};
use std::{collections::HashMap, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

#[path = "update_card_layout.rs"]
mod update_card_layout;

#[derive(Clone, Debug, PartialEq, Eq)]
enum PlaylistUpdateBulkOutcome {
    Accepted {
        run_id: Option<PlaylistUpdateRunId>,
        input_ids: Vec<u16>,
    },
    Conflict,
    /// The update queue refused the request; says why and when to retry.
    Rejected(JobRejectedDto),
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlaylistUpdateBulkSubmissionState {
    submitting_for: Option<WebSocketConnectionContext>,
}

impl PlaylistUpdateBulkSubmissionState {
    const fn is_submitting(&self) -> bool { self.submitting_for.is_some() }

    fn is_submitting_for(&self, connection_context: WebSocketConnectionContext) -> bool {
        self.submitting_for == Some(connection_context)
    }
}

enum PlaylistUpdateBulkSubmissionAction {
    Begin(WebSocketConnectionContext),
    ConnectionChanged,
    Finish(WebSocketConnectionContext),
}

fn reduce_playlist_update_bulk_submission(
    mut state: PlaylistUpdateBulkSubmissionState,
    action: PlaylistUpdateBulkSubmissionAction,
) -> PlaylistUpdateBulkSubmissionState {
    match action {
        PlaylistUpdateBulkSubmissionAction::Begin(connection_context) if !state.is_submitting() => {
            state.submitting_for = Some(connection_context);
        }
        PlaylistUpdateBulkSubmissionAction::ConnectionChanged => state.submitting_for = None,
        PlaylistUpdateBulkSubmissionAction::Finish(connection_context)
            if state.is_submitting_for(connection_context) =>
        {
            state.submitting_for = None;
        }
        PlaylistUpdateBulkSubmissionAction::Begin(_) | PlaylistUpdateBulkSubmissionAction::Finish(_) => {}
    }
    state
}

impl Reducible for PlaylistUpdateBulkSubmissionState {
    type Action = PlaylistUpdateBulkSubmissionAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        Rc::new(reduce_playlist_update_bulk_submission(*self, action))
    }
}

fn classify_bulk_outcome(
    result: Result<OperationRunAccepted, Error>,
    input_ids: Vec<u16>,
) -> PlaylistUpdateBulkOutcome {
    match result {
        Ok(accepted) => PlaylistUpdateBulkOutcome::Accepted { run_id: accepted.run_id, input_ids },
        Err(Error::Conflict(_)) => PlaylistUpdateBulkOutcome::Conflict,
        Err(Error::JobRejected(rejected)) => PlaylistUpdateBulkOutcome::Rejected(rejected),
        Err(_) => PlaylistUpdateBulkOutcome::Failed,
    }
}

fn current_bulk_outcome(
    request_connection_context: WebSocketConnectionContext,
    current_connection_context: WebSocketConnectionContext,
    outcome: PlaylistUpdateBulkOutcome,
) -> Option<PlaylistUpdateBulkOutcome> {
    request_connection_context.is_same_live_connection(current_connection_context).then_some(outcome)
}

fn current_status_response(
    requested_connection: WebSocketConnectionContext,
    current_connection: WebSocketConnectionContext,
    requested_revision: u64,
    current_revision: u64,
) -> bool {
    requested_connection == current_connection && requested_revision == current_revision
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PublishedTargetFigures {
    target_id: u16,
    name: String,
    live: usize,
    movies: usize,
    series: usize,
    published_at: u64,
}

fn published_target_figures(entries: &[Rc<UiTargetAnalyticsEntry>]) -> Vec<PublishedTargetFigures> {
    entries
        .iter()
        .filter_map(|entry| {
            let analytics = entry.analytics.as_ref()?;
            let published_at = analytics.published_at?;
            Some(PublishedTargetFigures {
                target_id: entry.target_id,
                name: entry.name.clone(),
                live: analytics.live.count,
                movies: analytics.vod.count,
                series: analytics.series.count,
                published_at,
            })
        })
        .collect()
}

fn published_figures_reload_event(message: &EventMessage) -> bool {
    matches!(
        message,
        EventMessage::PlaylistUpdate(_)
            | EventMessage::WebSocketStatus(true)
            | EventMessage::ConfigChange(ConfigType::Sources)
    )
}

fn visible_library_progress(progress: Option<&LibraryScanProgressEvent>) -> Option<(&str, bool)> {
    progress.and_then(|progress| {
        let message = progress.summary.message.trim();
        (!message.is_empty()).then_some((message, progress.summary.status == LibraryScanSummaryStatus::Error))
    })
}

fn playlist_update_card_status_action(
    message: &EventMessage,
    connection_context: WebSocketConnectionContext,
) -> Option<PlaylistUpdateCardStatusAction> {
    match message {
        EventMessage::WebSocketStatus(_) => Some(PlaylistUpdateCardStatusAction::ConnectionChanged(connection_context)),
        EventMessage::PlaylistUpdateProgress(progress) => {
            Some(PlaylistUpdateCardStatusAction::Progress { connection_context, progress: progress.clone() })
        }
        EventMessage::PlaylistUpdate(completed) => {
            Some(PlaylistUpdateCardStatusAction::Completed { connection_context, completed: completed.clone() })
        }
        _ => None,
    }
}

#[component]
pub fn PlaylistUpdateView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("Config context not found");
    let services_ctx = use_service_context();
    let can_write_playlist = services_ctx.auth.has_permission(Permission::PlaylistWrite);
    let can_write_library = services_ctx.auth.has_permission(Permission::LibraryWrite);
    let bulk_submission = use_reducer(PlaylistUpdateBulkSubmissionState::default);
    let library_progress = use_state(|| None::<LibraryScanProgressEvent>);
    let initial_connection_context = services_ctx.websocket.connection_context();
    let connection_context = use_state(|| initial_connection_context);
    let card_statuses = use_reducer(move || PlaylistUpdateCardStatuses::for_connection(initial_connection_context));
    let update_snapshot = use_state(|| None::<PlaylistUpdateViewSnapshotDto>);
    let scope_load_failed = use_state(|| false);
    let scope_revision = use_mut_ref(|| None::<Rc<str>>);
    let status_request_revision = use_mut_ref(|| 0_u64);
    let library_catalog = use_state(|| None::<LibraryStatus>);
    let now = use_state(current_time_secs);
    let can_read_playlist = services_ctx.auth.has_permission(Permission::PlaylistRead);
    let published_targets = use_state(|| Rc::new(Vec::<Rc<UiTargetAnalyticsEntry>>::new()));
    let published_generation = use_mut_ref(|| 0_u64);

    let reload_published_targets = {
        let services = services_ctx.clone();
        let published_targets = published_targets.clone();
        let published_generation = published_generation.clone();
        Callback::from(move |(): ()| {
            let generation = {
                let mut current = published_generation.borrow_mut();
                *current += 1;
                *current
            };
            if !services.auth.has_permission(Permission::PlaylistRead) {
                published_targets.set(Rc::new(Vec::new()));
                return;
            }
            let services = services.clone();
            let published_targets = published_targets.clone();
            let published_generation = published_generation.clone();
            spawn_local(async move {
                let result = services.playlist.get_target_analytics().await;
                if generation != *published_generation.borrow() {
                    return;
                }
                match result {
                    Ok(resp) => {
                        let items: Vec<Rc<UiTargetAnalyticsEntry>> = resp
                            .body
                            .map(|body| {
                                body.targets.into_iter().map(UiTargetAnalyticsEntry::from).map(Rc::new).collect()
                            })
                            .unwrap_or_default();
                        published_targets.set(Rc::new(items));
                    }
                    Err(err) => {
                        published_targets.set(Rc::new(Vec::new()));
                        warn!("Failed to load published target figures: {err}");
                    }
                }
            });
        })
    };

    let reload_update_status = {
        let services = services_ctx.clone();
        let update_snapshot = update_snapshot.clone();
        let scope_load_failed = scope_load_failed.clone();
        let scope_revision = scope_revision.clone();
        let library_catalog = library_catalog.clone();
        let card_statuses = card_statuses.clone();
        let status_request_revision = status_request_revision.clone();
        Callback::from(move |(): ()| {
            let services = services.clone();
            let update_snapshot = update_snapshot.clone();
            let scope_load_failed = scope_load_failed.clone();
            let scope_revision = scope_revision.clone();
            let library_catalog = library_catalog.clone();
            let card_statuses = card_statuses.clone();
            let status_request_revision = status_request_revision.clone();
            let request_connection = services.websocket.connection_context();
            let request_revision = {
                let mut revision = status_request_revision.borrow_mut();
                *revision = revision.saturating_add(1);
                *revision
            };
            spawn_local(async move {
                let response = if services.auth.has_permission(Permission::SourceRead) {
                    services.playlist.get_update_status().await
                } else {
                    Ok(None)
                };
                if !current_status_response(
                    request_connection,
                    services.websocket.connection_context(),
                    request_revision,
                    *status_request_revision.borrow(),
                ) {
                    return;
                }
                match response {
                    Ok(Some(mut snapshot)) => {
                        scope_load_failed.set(false);
                        if scope_revision.borrow().as_deref() != Some(&snapshot.revision) {
                            let revision: Rc<str> = Rc::from(snapshot.revision.as_str());
                            *scope_revision.borrow_mut() = Some(revision.clone());
                            card_statuses.dispatch(PlaylistUpdateCardStatusAction::ResetScope {
                                connection_context: request_connection,
                                revision,
                            });
                        }
                        card_statuses.dispatch(PlaylistUpdateCardStatusAction::RestoreActive {
                            connection_context: request_connection,
                            progress: std::mem::take(&mut snapshot.status.active_updates),
                        });
                        update_snapshot.set(Some(snapshot));
                    }
                    Ok(None) => scope_load_failed.set(services.auth.has_permission(Permission::SourceRead)),
                    Err(err) => {
                        scope_load_failed.set(true);
                        warn!("Failed to load playlist update status: {err}");
                    }
                }
                if services.auth.has_permission(Permission::LibraryRead) {
                    let response = services.config.get_library_status().await;
                    if !current_status_response(
                        request_connection,
                        services.websocket.connection_context(),
                        request_revision,
                        *status_request_revision.borrow(),
                    ) {
                        return;
                    }
                    match response {
                        Ok(status) => library_catalog.set(status),
                        Err(err) => {
                            warn!("Failed to load Library catalog status: {err}");
                        }
                    }
                }
            });
        })
    };

    {
        let now = now.clone();
        use_effect_with((), move |()| {
            let interval = Interval::new(60_000, move || now.set(current_time_secs()));
            move || drop(interval)
        });
    }

    // Existing playlist events remain the runtime source of truth. The socket
    // context bounds their run identity and execution order to one connection.
    {
        let card_statuses = card_statuses.clone();
        let library_progress = library_progress.clone();
        let reload_update_status = reload_update_status.clone();
        let reload_published_targets = reload_published_targets.clone();
        let services = services_ctx.clone();
        let connection_context = connection_context.clone();
        let bulk_submission = bulk_submission.clone();
        use_effect_with((), move |()| {
            let services_for_cleanup = services.clone();
            let services_for_events = services.clone();
            let current_connection_context = services.websocket.connection_context();
            connection_context.set(current_connection_context);
            card_statuses.dispatch(PlaylistUpdateCardStatusAction::ConnectionChanged(current_connection_context));
            let sub_id = services.event.subscribe(move |msg| {
                let current_connection_context = services_for_events.websocket.connection_context();
                if let Some(action) = playlist_update_card_status_action(&msg, current_connection_context) {
                    card_statuses.dispatch(action);
                }
                if published_figures_reload_event(&msg) {
                    reload_published_targets.emit(());
                }
                match msg {
                    EventMessage::WebSocketStatus(_) => {
                        connection_context.set(current_connection_context);
                        bulk_submission.dispatch(PlaylistUpdateBulkSubmissionAction::ConnectionChanged);
                        if current_connection_context.is_connected() {
                            reload_update_status.emit(());
                        }
                    }
                    EventMessage::PlaylistUpdate(_) | EventMessage::ConfigChange(_) => {
                        reload_update_status.emit(());
                    }
                    EventMessage::LibraryScanProgress(progress) => {
                        if progress.summary.result.is_some() {
                            reload_update_status.emit(());
                        }
                        library_progress.set(Some(progress));
                    }
                    _ => {}
                }
            });
            move || {
                services_for_cleanup.event.unsubscribe(sub_id);
            }
        });
    }

    // Subscribe before loading a snapshot so completion during the request wins.
    {
        let reload_update_status = reload_update_status.clone();
        let reload_published_targets = reload_published_targets.clone();
        use_effect_with((), move |()| {
            reload_update_status.emit(());
            reload_published_targets.emit(());
            || ()
        });
    }

    let library_enabled = config_ctx.config.as_ref().is_some_and(|c| c.config.is_library_enabled());
    let imdb_enabled = config_ctx.config.as_ref().is_some_and(|c| c.config.is_imdb_enabled());
    let imdb_updating = use_state(|| false);
    let (input_update_cards, input_update_run_views, bulk_scope) = config_ctx.config.as_ref().map_or_else(
        || (Vec::new(), Vec::new(), crate::model::PlaylistUpdateBulkScope::default()),
        |config| {
            let runtime_sources =
                update_snapshot.as_ref().map(|snapshot| playlist_update_sources(&config.sources, &snapshot.scope));
            let sources = runtime_sources.as_ref().unwrap_or(&config.sources);
            let fallback_status = PlaylistUpdateStatusDto::default();
            let fallback_card_statuses = PlaylistUpdateCardStatuses::default();
            let (statuses, card_statuses) = update_snapshot
                .as_ref()
                .map_or((&fallback_status, &fallback_card_statuses), |snapshot| (&snapshot.status, &*card_statuses));
            let cards = build_input_update_card_models(sources, statuses);
            let mut scope = playlist_update_bulk_scope(sources, &cards);
            if runtime_sources.is_none() {
                scope.visible_input_ids.clear();
            }
            let views = build_input_update_run_views(sources, &cards, card_statuses, statuses);
            (cards, views, scope)
        },
    );
    let input_update_cards_by_id =
        input_update_cards.into_iter().map(|model| (model.input_id, Rc::new(model))).collect::<HashMap<_, _>>();
    let update_revision = update_snapshot.as_ref().map(|snapshot| Rc::<str>::from(snapshot.revision.as_str()));
    let available_revision = if *scope_load_failed { None } else { update_revision.clone() };
    let on_scope_changed = {
        let scope_load_failed = scope_load_failed.clone();
        let reload_update_status = reload_update_status.clone();
        Callback::from(move |()| {
            scope_load_failed.set(true);
            reload_update_status.emit(());
        })
    };

    let handle_update = {
        let translate = translate.clone();
        let services = services_ctx.clone();
        let card_statuses = card_statuses.clone();
        let bulk_scope = bulk_scope.clone();
        let bulk_submission = bulk_submission.clone();
        let connection_context = connection_context.clone();
        let scope_revision = scope_revision.clone();
        let rendered_revision = available_revision.clone();
        Callback::from(move |_| {
            let request_connection_context = *connection_context;
            if !can_write_playlist
                || bulk_submission.is_submitting()
                || !bulk_scope.can_submit
                || !services.websocket.is_current_connection(request_connection_context)
            {
                return;
            }
            bulk_submission.dispatch(PlaylistUpdateBulkSubmissionAction::Begin(request_connection_context));
            let services = services.clone();
            let translate = translate.clone();
            let card_statuses = card_statuses.clone();
            let input_ids = bulk_scope.visible_input_ids.clone();
            let bulk_submission = bulk_submission.clone();
            let scope_revision = scope_revision.clone();
            let rendered_revision = rendered_revision.clone();
            spawn_local(async move {
                let Some(outcome) = current_bulk_outcome(
                    request_connection_context,
                    services.websocket.connection_context(),
                    classify_bulk_outcome(services.playlist.update_all_inputs().await, input_ids),
                ) else {
                    return;
                };
                match outcome {
                    PlaylistUpdateBulkOutcome::Accepted { run_id: Some(run_id), input_ids } => {
                        if rendered_revision.is_some() && *scope_revision.borrow() == rendered_revision {
                            card_statuses.dispatch(PlaylistUpdateCardStatusAction::Accepted(
                                PlaylistUpdateAcceptedScope {
                                    connection_context: request_connection_context,
                                    run_id,
                                    input_ids,
                                    refresh_policy: Some(InputRefreshPolicy::NORMAL),
                                },
                            ));
                        }
                        services.toastr.success(translate.t("MESSAGES.PLAYLIST_UPDATE.SUCCESS"));
                    }
                    PlaylistUpdateBulkOutcome::Accepted { run_id: None, .. } => {
                        services.toastr.success(translate.t("MESSAGES.PLAYLIST_UPDATE.SUCCESS"));
                    }
                    PlaylistUpdateBulkOutcome::Conflict => {
                        services.toastr.warning(translate.t("MESSAGES.PLAYLIST_UPDATE.BULK_BUSY"));
                    }
                    PlaylistUpdateBulkOutcome::Rejected(rejected) => {
                        services.toastr.warning(job_rejected_message(|key| translate.t(key), &rejected));
                    }
                    PlaylistUpdateBulkOutcome::Failed => {
                        services.toastr.error(translate.t("MESSAGES.PLAYLIST_UPDATE.FAIL"));
                    }
                }
                bulk_submission.dispatch(PlaylistUpdateBulkSubmissionAction::Finish(request_connection_context));
            });
        })
    };

    let handle_imdb_update = {
        let translate = translate.clone();
        let services = services_ctx.clone();
        let imdb_updating = imdb_updating.clone();
        Callback::from(move |_| {
            if !can_write_playlist || *imdb_updating {
                return;
            }
            imdb_updating.set(true);
            let services = services.clone();
            let translate = translate.clone();
            let imdb_updating = imdb_updating.clone();
            spawn_local(async move {
                match services.playlist.update_imdb_ratings().await {
                    Ok(Some(response)) => {
                        services.toastr.success(
                            translate.t("MESSAGES.IMDB.SUCCESS").replace("{rows}", &response.rows.to_string()),
                        );
                    }
                    Ok(None) => {
                        services.toastr.success(translate.t("MESSAGES.IMDB.SUCCESS").replace("{rows}", "0"));
                    }
                    // The IMDb lane's queue is full; the update was never queued.
                    Err(Error::JobRejected(rejected)) => {
                        services.toastr.warning(job_rejected_message(|key| translate.t(key), &rejected));
                    }
                    Err(Error::Conflict(message)) => {
                        let feedback = ImdbConflictFeedback::from_message(&message);
                        let text = translate.t(feedback.i18n_key());
                        match feedback {
                            ImdbConflictFeedback::AlreadyRunning => services.toastr.info(text),
                            ImdbConflictFeedback::Cancelled | ImdbConflictFeedback::Expired => {
                                services.toastr.warning(text);
                            }
                        }
                    }
                    Err(_) => {
                        services.toastr.error(translate.t("MESSAGES.IMDB.FAIL"));
                    }
                }
                imdb_updating.set(false);
            });
        })
    };

    let on_request_accepted = {
        let card_statuses = card_statuses.clone();
        let scope_revision = scope_revision.clone();
        let rendered_revision = update_revision.clone();
        Callback::from(move |accepted| {
            if rendered_revision.is_some() && *scope_revision.borrow() == rendered_revision {
                card_statuses.dispatch(PlaylistUpdateCardStatusAction::Accepted(accepted));
            }
        })
    };

    let library_progress_view = visible_library_progress(library_progress.as_ref());
    let published_figures = published_target_figures(&published_targets);
    let open_target_stats = Callback::from(move |_: String| set_location_hash(ViewType::PlaylistStats.as_str()));

    let cards_grid = use_node_ref();
    update_card_layout::use_update_card_layout(
        cards_grid.clone(),
        input_update_run_views.iter().map(|view| view.input_id).collect(),
    );
    html! {
      <div class="tp__playlist-update-view">
         <PageHeader title={translate.t("LABEL.UPDATE")}>
        { html_if!(can_write_playlist && imdb_enabled, {
            <TextButton name="update_imdb_ratings"
                   icon="Refresh"
                   disabled={*imdb_updating}
                   title={ translate.t("LABEL.UPDATE_IMDB_RATINGS")}
                   onclick={handle_imdb_update}></TextButton>
        })}
        { html_if!(can_write_playlist, {
            <TextButton name="playlist_update"
                   icon="Refresh"
                   disabled={bulk_submission.is_submitting()
                       || !bulk_scope.can_submit
                       || !connection_context.is_connected()}
                   title={ translate.t("LABEL.UPDATE_ALL_INPUTS")}
                   onclick={handle_update}></TextButton>
        })}
         </PageHeader>
         {html_if!(*scope_load_failed, {
             <section class="tp__playlist-update-view__library-status tp__playlist-update-view__library-status--error">
                 <p role="alert">{translate.t("MESSAGES.PLAYLIST_UPDATE.SCOPE_LOAD_FAILED")}</p>
                 <TextButton name="retry_playlist_update_scope" icon="Refresh" title={translate.t("LABEL.RETRY")}
                     onclick={reload_update_status.reform(|_: String| ())} />
             </section>
         })}
         {if let Some((message, is_error)) = library_progress_view {
             html! {
                 <section
                     class={classes!(
                         "tp__playlist-update-view__library-status",
                         is_error.then_some("tp__playlist-update-view__library-status--error"),
                     )}
                     role="status"
                     aria-live="polite"
                 >
                     {message}
                 </section>
             }
         } else {
             Html::default()
         }}
         {html_if!(!published_figures.is_empty(), {
             <section class="tp__playlist-update-view__published" aria-label={translate.t("MESSAGES.PLAYLIST_UPDATE.PUBLISHED_PER_TARGET")}>
                 <header class="tp__playlist-update-view__published-head">
                     <h3>{translate.t("MESSAGES.PLAYLIST_UPDATE.PUBLISHED_PER_TARGET")}</h3>
                     {html_if!(can_read_playlist, {
                         <TextButton name="playlist_update_target_stats"
                             title={translate.t("LABEL.PLAYLIST_STATS")}
                             onclick={open_target_stats.clone()} />
                     })}
                 </header>
                 <ul class="tp__playlist-update-view__published-list">
                     {for published_figures.iter().map(|figure| html! {
                         <li key={figure.target_id} class="tp__playlist-update-view__published-row">
                             <span class="tp__playlist-update-view__published-name">{figure.name.clone()}</span>
                             <span class="tp__playlist-update-view__published-counts">
                                 {translate.t("MESSAGES.PLAYLIST_UPDATE.CONTENT_LIVE")}{" "}
                                 <bdi dir="ltr">{figure.live}</bdi>{" · "}
                                 {translate.t("MESSAGES.PLAYLIST_UPDATE.CONTENT_MOVIES")}{" "}
                                 <bdi dir="ltr">{figure.movies}</bdi>{" · "}
                                 {translate.t("MESSAGES.PLAYLIST_UPDATE.CONTENT_SERIES")}{" "}
                                 <bdi dir="ltr">{figure.series}</bdi>
                             </span>
                             <time class="tp__playlist-update-view__published-time">
                                 {format_relative_time(relative_time(figure.published_at, *now), &translate)}
                             </time>
                         </li>
                     })}
                 </ul>
             </section>
         })}
        <div class="tp__playlist-update-view__cards">
         <div ref={cards_grid} class="tp__playlist-update-view__cards-grid">
            {for input_update_run_views.into_iter().map(|view| view.with_library_catalog(library_catalog.as_ref())).filter_map(|view| {
                let input_id = view.input_id;
                input_update_cards_by_id.get(&input_id).map(|model| html! {
                    <InputUpdateCard
                        key={model.input_name.to_string()}
                        model={Rc::clone(model)}
                        view={Rc::new(view)}
                        now={*now}
                        connection_context={*connection_context}
                        on_request_accepted={on_request_accepted.clone()}
                        update_revision={available_revision.clone()}
                        on_scope_changed={on_scope_changed.clone()}
                        can_submit={can_write_playlist && (model.capabilities != InputUpdateCapabilities::Rescan
                            || (can_write_library && library_enabled))}
                    />
                })
            })}
         </div>
         </div>
      </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImdbConflictFeedback {
    AlreadyRunning,
    Cancelled,
    Expired,
}

impl ImdbConflictFeedback {
    fn from_message(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("cancelled") {
            Self::Cancelled
        } else if lower.contains("expired") {
            Self::Expired
        } else {
            Self::AlreadyRunning
        }
    }

    const fn i18n_key(self) -> &'static str {
        match self {
            Self::AlreadyRunning => "MESSAGES.IMDB.ALREADY_RUNNING",
            Self::Cancelled => "MESSAGES.IMDB.CANCELLED",
            Self::Expired => "MESSAGES.IMDB.EXPIRED",
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn playlist_update_status_reload_rejects_older_responses_and_previous_socket_epochs() {
        let active = super::WebSocketConnectionContext::new(3, true);
        assert!(super::current_status_response(active, active, 5, 5));
        assert!(!super::current_status_response(active, active, 4, 5));
        assert!(!super::current_status_response(active, super::WebSocketConnectionContext::new(4, true), 5, 5));
        assert!(!super::current_status_response(active, super::WebSocketConnectionContext::new(3, false), 5, 5));
    }

    use super::{
        classify_bulk_outcome, current_bulk_outcome, playlist_update_card_status_action,
        reduce_playlist_update_bulk_submission, visible_library_progress, ImdbConflictFeedback,
        PlaylistUpdateBulkOutcome, PlaylistUpdateBulkSubmissionAction, PlaylistUpdateBulkSubmissionState,
    };
    use crate::{
        error::Error,
        model::{
            EventMessage, InputUpdateCardStatus, PlaylistUpdateAcceptedScope, PlaylistUpdateCardStatusAction,
            PlaylistUpdateCardStatuses,
        },
        services::WebSocketConnectionContext,
    };
    use shared::model::{
        InputRefreshPolicy, LibraryScanProgressEvent, LibraryScanSummary, LibraryScanSummaryStatus,
        OperationRunAccepted, PlaylistUpdateProgressEvent, PlaylistUpdateRunId, PlaylistUpdateRunOrder,
        PlaylistUpdateRunStateEvent, PlaylistUpdateState,
    };
    use std::rc::Rc;
    use yew::Reducible;

    #[test]
    fn playlist_update_action_library_card_uses_common_update_endpoint_not_header_scan() {
        let source = include_str!("input_update_card.rs");
        assert!(source.split_whitespace().collect::<String>().contains("services.playlist.update_input("));
        assert!(!source.contains("props.on_update_library"));
        assert!(source.contains("InputUpdateCapabilities::Rescan"));
    }

    #[test]
    fn playlist_update_view_header_has_only_bulk_action_and_keeps_library_read_and_progress() {
        let source = include_str!("playlist_update_view.rs").split("#[cfg(test)]").next().unwrap();
        let header = source.split_once("<PageHeader").unwrap().1.split_once("{html_if!(*scope_load_failed").unwrap().0;
        assert_eq!(header.matches("<TextButton").count(), 2, "bulk action and imdb update belong in the header");
        assert!(header.contains("LABEL.UPDATE_ALL_INPUTS"));
        assert!(header.contains("LABEL.UPDATE_IMDB_RATINGS"));
        assert!(header.contains("can_write_playlist"));
        assert!(header.contains("can_write_playlist && imdb_enabled"));
        assert!(header.contains("update_imdb_ratings"));
        assert!(header.contains("!connection_context.is_connected()"));
        assert!(!source.contains("handle_update_content"));
        assert!(!source.contains("ACTION_UPDATE_LIBRARY"));
        assert!(!source.contains("library_updating"));
        assert!(source.contains("services.config.get_library_status().await"));
        assert!(source.contains("services.playlist.update_imdb_ratings().await"));
        assert!(source.contains("MESSAGES.IMDB.SUCCESS"));
        assert!(source.contains("MESSAGES.IMDB.ALREADY_RUNNING"));
        assert!(source.contains("MESSAGES.IMDB.FAIL"));
        assert!(source.contains("EventMessage::LibraryScanProgress(progress)"));
        assert!(source.contains("can_write_library && library_enabled"));

        let service = include_str!("../../../services/config_service.rs");
        assert!(!service.contains("pub async fn update_library("));
        assert!(service.contains("pub async fn get_library_status("));
        assert!(!service.contains("pub async fn update_imdb_ratings("));

        let playlist_service = include_str!("../../../services/playlist_service.rs");
        assert!(playlist_service.contains("pub async fn update_imdb_ratings("));
    }

    fn reduce_event(
        state: Rc<PlaylistUpdateCardStatuses>,
        message: EventMessage,
        connection_context: WebSocketConnectionContext,
    ) -> Rc<PlaylistUpdateCardStatuses> {
        let action = playlist_update_card_status_action(&message, connection_context)
            .expect("playlist lifecycle event should map to a card action");
        state.reduce(action)
    }

    fn reduce_bulk_submission(
        state: PlaylistUpdateBulkSubmissionState,
        action: PlaylistUpdateBulkSubmissionAction,
    ) -> PlaylistUpdateBulkSubmissionState {
        reduce_playlist_update_bulk_submission(state, action)
    }

    const fn connection(socket_epoch: u64) -> WebSocketConnectionContext {
        WebSocketConnectionContext::new(socket_epoch, true)
    }

    #[test]
    fn playlist_update_bulk_conflict_and_failure_never_return_a_queued_card_scope() {
        let conflict = classify_bulk_outcome(Err(Error::Conflict("busy".to_string())), vec![1, 2]);
        let failure = classify_bulk_outcome(Err(Error::RequestError), vec![1, 2]);
        let rejected = shared::model::JobRejectedDto {
            error: "queue full".to_string(),
            reason: shared::model::JobRejectReason::QueueFull,
            lane: shared::model::JOB_LANE_PLAYLIST_UPDATE.to_string(),
            queued: 16,
            queue_size: 16,
            retry_after_secs: Some(30),
        };
        let refused = classify_bulk_outcome(Err(Error::JobRejected(rejected.clone())), vec![1, 2]);

        assert_eq!(conflict, PlaylistUpdateBulkOutcome::Conflict);
        assert_eq!(failure, PlaylistUpdateBulkOutcome::Failed);
        assert_eq!(refused, PlaylistUpdateBulkOutcome::Rejected(rejected));
    }

    #[test]
    fn playlist_update_bulk_accepted_request_preserves_the_complete_card_scope() {
        let run_id = PlaylistUpdateRunId::from("bulk-run");
        assert_eq!(
            classify_bulk_outcome(Ok(OperationRunAccepted::playlist_update(run_id.clone())), vec![30, 20]),
            PlaylistUpdateBulkOutcome::Accepted { run_id: Some(run_id), input_ids: vec![30, 20] }
        );
    }

    #[test]
    fn playlist_update_view_mixed_input_capabilities_keep_run_results_and_library_progress_separate() {
        use crate::model::{build_input_update_card_models, playlist_update_bulk_scope};
        use shared::{
            model::{ConfigInputDto, ConfigSourceDto, ConfigTargetDto, InputType, SourcesConfigDto},
            utils::Internable,
        };
        let sources = SourcesConfigDto {
            inputs: [
                (41, InputType::M3u),
                (7, InputType::Stalker),
                (3, InputType::XtreamBatch),
                (9, InputType::Library),
            ]
            .into_iter()
            .map(|(id, input_type)| ConfigInputDto {
                id,
                input_type,
                name: format!("input-{id}").intern(),
                ..ConfigInputDto::default()
            })
            .collect(),
            sources: vec![ConfigSourceDto {
                inputs: vec!["input-41".intern(), "input-7".intern(), "input-3".intern()],
                targets: vec![ConfigTargetDto { id: 20, name: "target".to_owned(), ..ConfigTargetDto::default() }],
            }],
            ..SourcesConfigDto::default()
        };
        let cards = build_input_update_card_models(&sources, &Default::default());
        let scope = playlist_update_bulk_scope(&sources, &cards);
        assert_eq!(scope.visible_input_ids, [41, 7, 3]);
        assert!(cards[2].capabilities.supports(InputRefreshPolicy::FORCE));
        let context = connection(1);
        let mut state = Rc::new(PlaylistUpdateCardStatuses::for_connection(context));
        state = state.reduce(PlaylistUpdateCardStatusAction::Accepted(PlaylistUpdateAcceptedScope {
            connection_context: context,
            run_id: "mixed".into(),
            input_ids: scope.visible_input_ids,
            refresh_policy: Some(InputRefreshPolicy::NORMAL),
        }));
        for (input_id, outcome, message) in [
            (41, PlaylistUpdateState::Success, "M3U completed"),
            (7, PlaylistUpdateState::Partial, "cluster rejected"),
            (3, PlaylistUpdateState::Failure, "technical input error"),
        ] {
            state = reduce_event(
                state,
                EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::input_completed(
                    "mixed".into(),
                    42.into(),
                    input_id,
                    outcome,
                    "same-display-name",
                    message,
                )),
                context,
            );
        }
        state = reduce_event(
            state,
            EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                "mixed".into(),
                42.into(),
                PlaylistUpdateState::Failure,
            )),
            context,
        );
        for (input_id, status, detail) in [
            (41, InputUpdateCardStatus::Success, "M3U completed"),
            (7, InputUpdateCardStatus::Partial, "cluster rejected"),
            (3, InputUpdateCardStatus::Failed, "technical input error"),
        ] {
            assert_eq!(state.for_input(input_id).status(), status);
            assert_eq!(state.for_input(input_id).details(), [detail]);
        }
        assert_eq!(state.for_input(9).status(), InputUpdateCardStatus::Ready);
        assert_eq!(state.for_input(9).details().len(), 0);
        let library = LibraryScanProgressEvent {
            summary: LibraryScanSummary {
                status: LibraryScanSummaryStatus::Success,
                message: "Library completed".to_owned(),
                result: None,
            },
        };
        assert!(
            playlist_update_card_status_action(&EventMessage::LibraryScanProgress(library.clone()), context).is_none()
        );
        assert_eq!(visible_library_progress(Some(&library)), Some(("Library completed", false)));
        assert_eq!(visible_library_progress(None), None);
    }

    #[test]
    fn playlist_update_view_follow_up_order_and_early_failure_do_not_depend_on_http_acceptance() {
        for progresses in [false, true] {
            let context = connection(1);
            let mut state = Rc::new(PlaylistUpdateCardStatuses::for_connection(context));
            state = state.reduce(PlaylistUpdateCardStatusAction::Accepted(PlaylistUpdateAcceptedScope {
                connection_context: context,
                run_id: "r2".into(),
                input_ids: vec![41],
                refresh_policy: Some(InputRefreshPolicy::NORMAL),
            }));
            state = reduce_event(
                state,
                EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::input_completed(
                    "r1".into(),
                    1.into(),
                    41,
                    PlaylistUpdateState::Success,
                    "M3U",
                    "r1 completed",
                )),
                context,
            );
            state = reduce_event(
                state,
                EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                    "r1".into(),
                    1.into(),
                    PlaylistUpdateState::Success,
                )),
                context,
            );
            assert_eq!(state.for_input(41).status(), InputUpdateCardStatus::Queued);
            if progresses {
                state = reduce_event(
                    state,
                    EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::input_completed(
                        "r2".into(),
                        2.into(),
                        41,
                        PlaylistUpdateState::Failure,
                        "M3U",
                        "r2 failed",
                    )),
                    context,
                );
            }
            state = reduce_event(
                state,
                EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                    "r2".into(),
                    2.into(),
                    PlaylistUpdateState::Failure,
                )),
                context,
            );
            state = state.reduce(PlaylistUpdateCardStatusAction::Accepted(PlaylistUpdateAcceptedScope {
                connection_context: context,
                run_id: "r1".into(),
                input_ids: vec![41],
                refresh_policy: Some(InputRefreshPolicy::NORMAL),
            }));
            state = reduce_event(
                state,
                EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                    "r1".into(),
                    1.into(),
                    PlaylistUpdateState::Success,
                )),
                context,
            );
            assert_eq!(state.for_input(41).status(), InputUpdateCardStatus::Failed);
            assert_eq!(state.for_input(41).details(), if progresses { vec!["r2 failed"] } else { vec![] });
        }
    }

    #[test]
    fn playlist_update_bulk_stale_callback_cannot_finish_new_connection_submission() {
        let connection_a = connection(1);
        let connection_b = connection(2);
        let state = reduce_bulk_submission(
            PlaylistUpdateBulkSubmissionState::default(),
            PlaylistUpdateBulkSubmissionAction::Begin(connection_a),
        );
        let state = reduce_bulk_submission(state, PlaylistUpdateBulkSubmissionAction::ConnectionChanged);
        let state = reduce_bulk_submission(state, PlaylistUpdateBulkSubmissionAction::Begin(connection_b));

        assert_eq!(
            current_bulk_outcome(
                connection_a,
                connection_b,
                PlaylistUpdateBulkOutcome::Accepted { run_id: Some("stale-a".into()), input_ids: vec![7] },
            ),
            None
        );
        let state = reduce_bulk_submission(state, PlaylistUpdateBulkSubmissionAction::Finish(connection_a));
        assert!(state.is_submitting_for(connection_b));

        assert!(matches!(
            current_bulk_outcome(
                connection_b,
                connection_b,
                PlaylistUpdateBulkOutcome::Accepted { run_id: Some("current-b".into()), input_ids: vec![7] },
            ),
            Some(PlaylistUpdateBulkOutcome::Accepted { .. })
        ));
        let state = reduce_bulk_submission(state, PlaylistUpdateBulkSubmissionAction::Finish(connection_b));
        assert!(!state.is_submitting());
    }

    #[test]
    fn playlist_update_status_view_lifecycle_resets_before_events_from_the_new_socket() {
        let runtime_a = WebSocketConnectionContext::new(1, true);
        let runtime_a_disconnected = WebSocketConnectionContext::new(1, false);
        let runtime_b = WebSocketConnectionContext::new(2, true);
        let r1 = PlaylistUpdateRunId::from("r1");
        let r2 = PlaylistUpdateRunId::from("r2");
        let state = Rc::new(PlaylistUpdateCardStatuses::for_connection(runtime_a));
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::input_completed(
                r1.clone(),
                PlaylistUpdateRunOrder::from(42),
                7,
                PlaylistUpdateState::Success,
                "input-7",
                "r1 success",
            )),
            runtime_a,
        );
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                r1.clone(),
                PlaylistUpdateRunOrder::from(42),
                PlaylistUpdateState::Success,
            )),
            runtime_a,
        );
        assert_eq!(state.for_input(7).status(), InputUpdateCardStatus::Success);

        let state = reduce_event(state, EventMessage::WebSocketStatus(false), runtime_a_disconnected);
        let state = reduce_event(state, EventMessage::WebSocketStatus(true), runtime_b);
        let state = state.reduce(PlaylistUpdateCardStatusAction::Accepted(PlaylistUpdateAcceptedScope {
            connection_context: runtime_b,
            run_id: r2.clone(),
            input_ids: vec![7],
            refresh_policy: Some(InputRefreshPolicy::NORMAL),
        }));
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::for_run_input(
                r2.clone(),
                PlaylistUpdateRunOrder::from(1),
                7,
                "input-7",
                "r2 started",
            )),
            runtime_b,
        );
        assert_eq!(state.for_input(7).status(), InputUpdateCardStatus::Updating);
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::input_completed(
                r2.clone(),
                PlaylistUpdateRunOrder::from(1),
                7,
                PlaylistUpdateState::Failure,
                "input-7",
                "r2 failed",
            )),
            runtime_b,
        );
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                r2,
                PlaylistUpdateRunOrder::from(1),
                PlaylistUpdateState::Failure,
            )),
            runtime_b,
        );
        let state = state.reduce(PlaylistUpdateCardStatusAction::Accepted(PlaylistUpdateAcceptedScope {
            connection_context: runtime_a,
            run_id: r1.clone(),
            input_ids: vec![7],
            refresh_policy: Some(InputRefreshPolicy::NORMAL),
        }));
        let state = reduce_event(
            state,
            EventMessage::PlaylistUpdate(PlaylistUpdateRunStateEvent::correlated(
                r1,
                PlaylistUpdateRunOrder::from(42),
                PlaylistUpdateState::Success,
            )),
            runtime_a,
        );

        assert_eq!(state.for_input(7).status(), InputUpdateCardStatus::Failed);
        assert_eq!(state.for_input(7).details(), ["r2 started", "r2 failed"]);
    }

    #[test]
    fn library_update_progress_is_absent_without_an_event_and_visible_with_content() {
        assert_eq!(visible_library_progress(None), None);

        let progress = LibraryScanProgressEvent {
            summary: LibraryScanSummary {
                status: LibraryScanSummaryStatus::Success,
                message: "Scan completed".to_string(),
                result: None,
            },
        };
        assert_eq!(visible_library_progress(Some(&progress)), Some(("Scan completed", false)));

        let empty = LibraryScanProgressEvent {
            summary: LibraryScanSummary {
                status: LibraryScanSummaryStatus::Error,
                message: "  ".to_string(),
                result: None,
            },
        };
        assert_eq!(visible_library_progress(Some(&empty)), None);
    }

    #[test]
    fn playlist_update_bulk_and_status_translations_exist_in_every_frontend_locale() -> Result<(), serde_json::Error> {
        let locales = [
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("ru", include_str!("../../../../public/assets/i18n/ru.json")),
            ("ar", include_str!("../../../../public/assets/i18n/ar.json")),
        ];
        let pointers = [
            "/LABEL/UPDATE_ALL_INPUTS",
            "/LABEL/UPDATE_STATUS_READY",
            "/LABEL/UPDATE_STATUS_QUEUED",
            "/LABEL/UPDATE_STATUS_UPDATING",
            "/LABEL/UPDATE_STATUS_SUCCESS",
            "/LABEL/UPDATE_STATUS_PARTIAL",
            "/LABEL/UPDATE_STATUS_FAILED",
            "/MESSAGES/PLAYLIST_UPDATE/BULK_BUSY",
        ];

        for (locale, source) in locales {
            let translations: serde_json::Value = serde_json::from_str(source)?;
            for pointer in pointers {
                assert!(
                    translations
                        .pointer(pointer)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty()),
                    "missing {pointer} translation for {locale}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn playlist_update_view_responsive_layout_keeps_cards_as_the_only_scroll_region() {
        let styles = include_str!("../../../../scss/app/components/playlist/_playlist_update_view.scss");

        for declaration in [
            "container: update-list / inline-size;",
            "@container update-list (min-width: 1100px)",
            "@container update-card (width < 480px)",
            "grid-template-columns: repeat(2, minmax(0, 1fr));",
            "@media (max-width: size.$mobile-breakpoint)",
            "grid-template-columns: minmax(0, 1fr);",
            "flex-flow: row wrap;",
            "min-height: 0;",
            "overflow-y: auto;",
            "overflow-x: hidden;",
        ] {
            assert!(styles.contains(declaration), "missing responsive layout declaration: {declaration}");
        }
        assert!(!styles.contains("overflow-x: auto"));
    }

    #[test]
    fn playlist_update_view_uses_the_anchored_select_without_legacy_action_menus() {
        let card_source = include_str!("input_update_card.rs");

        assert!(card_source.contains("<Select"));
        assert!(card_source.contains("tp__playlist-update-view__policy-select"));
        assert!(card_source.contains("icon={Some(\"ChevronDown\".to_string())}"));
        assert!(card_source.contains("popup_width={PopupMenuWidth::MatchAnchor}"));
        assert!(card_source.contains("popup_placement={PopupMenuPlacement::BottomEnd}"));
        assert!(!card_source.contains("<PopupMenu"));
        assert!(!card_source.contains("<DropDownIconButton"));
    }

    #[test]
    fn input_update_card_action_hint_follows_controls_and_is_accessibly_linked() {
        let source = include_str!("input_update_card.rs");
        let actions = source.split_once("<div class=\"tp__playlist-update-view__action-area\">").unwrap().1;
        let select = actions.find("<Select").unwrap();
        let start = actions.find("name={format!(\"input_update_{}\", model.input_id)}").unwrap();
        let hint = actions.find("<p id={policy_description_id}").unwrap();
        assert!(select < start && start < hint);
        assert!(actions.contains("aria_describedby={policy_description_id.clone()}"));
        assert!(actions.contains("{policy_description}"));
        assert!(!source.contains("TitledCard"));
        assert!(!source.contains("tp__playlist-update-view__action-label"));
        assert!(actions.contains("effective_policy.bypasses_quality().then_some"));
    }

    #[test]
    fn playlist_update_view_markup_exposes_card_and_control_accessibility_contracts() {
        let card_source = include_str!("input_update_card.rs");

        for marker in [
            "<article aria-labelledby={heading_id.clone()}>",
            "<details class=\"tp__playlist-update-view__update-details\">",
            "<summary>{translate(\"MESSAGES.PLAYLIST_UPDATE.UPDATE_DETAILS\")}</summary>",
            "role=\"list\"",
            "role=\"listitem\"",
            "role=\"group\"",
            "aria-labelledby={target_group_heading_id}",
            "aria_pressed={Some(all_selection.aria_pressed().to_string())}",
            "aria-live=\"polite\"",
            "aria_describedby={policy_description_id.clone()}",
            "aria_label={Some(start_aria_label)}",
        ] {
            assert!(card_source.contains(marker), "missing accessibility marker: {marker}");
        }
    }

    #[test]
    fn playlist_update_view_reuses_global_buttons_without_chip_or_primary_overrides() {
        let card_source = include_str!("input_update_card.rs");
        let view_source = include_str!("playlist_update_view.rs").split("#[cfg(test)]").next().unwrap();
        let styles = include_str!("../../../../scss/app/components/playlist/_playlist_update_view.scss");

        assert!(!card_source.contains("<button"));
        assert!(!card_source.contains("tp__chip"));
        assert!(!card_source.contains("class=\"primary\""));
        assert!(card_source.contains("aria_pressed={Some(selection.aria_pressed().to_string())}"));
        assert!(!view_source.contains("class=\"primary\""));
        assert!(!styles.contains("min-height: 2.25rem"));
        assert!(!styles.contains("font: inherit"));
        assert!(!styles.contains("var(--tag-active-background-color)"));
    }

    #[test]
    fn playlist_update_view_target_buttons_use_active_state_without_confirmation_icons() {
        let card_source = include_str!("input_update_card.rs");
        let targets = card_source
            .split_once("<section class=\"tp__playlist-update-view__input-targets\">")
            .unwrap()
            .1
            .split_once("</section>")
            .unwrap()
            .0;

        assert_eq!(targets.matches("<TextButton").count(), 2);
        assert!(!targets.contains("icon="));
        assert!(targets.contains("(all_selection == TargetSelectionState::All).then_some(\"active\")"));
        assert!(!targets.contains("(all_selection != TargetSelectionState::Empty).then_some(\"active\")"));
        // Target buttons are selections; a partial selection is not drawn as a "mixed" All button.
        assert!(!targets.contains("then_some(\"mixed\")"));
        assert!(targets.contains("selected.then_some(\"active\")"));
        assert!(targets.contains("aria_pressed={Some(all_selection.aria_pressed().to_string())}"));
        assert!(targets.contains("aria_pressed={Some(selection.aria_pressed().to_string())}"));
    }

    #[test]
    fn playlist_update_view_target_selection_keeps_standard_button_typography() {
        let buttons = include_str!("../../../../scss/app/components/_text_button.scss");
        let cards = include_str!("../../../../scss/app/components/playlist/_playlist_update_view.scss");
        assert!(buttons.split_once(".tp__text-button.active,").unwrap().0.contains("font-weight: bold;"));
        let (active_block, _) =
            buttons.split_once(".tp__text-button.active,").unwrap().1.split_once(".tp__text-button__badge").unwrap();
        assert!(!active_block.contains("font-weight"));
        let target_styles = cards.split_once("&__target-toggle {").unwrap().1.split_once("&__action-area").unwrap().0;
        assert!(!target_styles.contains("font-weight"));
        assert!(!target_styles.contains("font:"));
    }

    #[test]
    fn playlist_update_view_shared_columns_keep_targets_and_controls_aligned() {
        let styles = include_str!("../../../../scss/app/components/playlist/_playlist_update_view.scss");
        assert!(styles.contains("&__input-facts,\n  &__input-actions"));
        assert!(styles.contains("grid-template-columns: minmax(0, 1fr) var(--update-action-width);"));
        assert!(styles.contains("--update-action-width: 220px;"));
        assert!(styles.contains("--update-control-gap: 12px;"));
        assert!(styles.contains("--update-card-spacing: 20px;"));
        assert!(styles.contains("--update-card-spacing: 16px;"));
        assert!(!styles.contains("&__policy-notes"));
    }

    #[test]
    fn playlist_update_view_builds_and_passes_the_block_17_read_model() {
        let source = include_str!("playlist_update_view.rs").split("#[cfg(test)]").next().unwrap();
        let card_source = include_str!("input_update_card.rs").split("#[cfg(test)]").next().unwrap();

        assert!(source.contains("playlist_update_sources(&config.sources, &snapshot.scope)"));
        assert!(source.contains("build_input_update_run_views(sources, &cards, card_statuses, statuses)"));
        assert!(source.contains("(model.input_id, Rc::new(model))"));
        assert!(source.contains("input_update_cards_by_id.get(&input_id)"));
        assert!(source.contains("view={Rc::new(view)}"));
        assert!(card_source.contains("pub view: Rc<InputUpdateRunView>"));
        assert!(card_source.contains("{card_status_badge(&view, |key| translate.t(key))}"));
        assert!(card_source.contains("last_update_view_model(view.last_update_at, props.now)"));
        assert!(!card_source.contains("props.runtime"));
    }

    #[test]
    fn playlist_update_view_keeps_progress_inside_details_without_a_permanent_logbox() {
        let source = include_str!("input_update_card.rs").split("#[cfg(test)]").next().unwrap();
        let styles = include_str!("../../../../scss/app/components/playlist/_playlist_update_view.scss");
        let disclosure = source.split_once("<details class=\"tp__playlist-update-view__update-details\">").unwrap().1;

        assert!(disclosure.contains("if !view.localized_progress_details.is_empty()"));
        assert!(disclosure.contains("tp__playlist-update-view__progress-details"));
        assert!(!source.contains("tp__playlist-update-view__input-details"));
        assert!(!styles.contains("&__input-details"));
        assert!(!styles.contains("font-family: ui-monospace"));
    }

    #[test]
    fn published_target_figures_keep_exact_last_published_counts_and_times() {
        use super::published_target_figures;
        use crate::model::UiTargetAnalyticsEntry;
        use shared::model::{ClusterAnalytics, TargetAnalyticsDto, TargetAnalyticsEntryDto, TARGET_ANALYTICS_VERSION};
        use std::rc::Rc;

        let analytics = |live: usize, movies: usize, series: usize, updated_at: u64, published_at: Option<u64>| {
            TargetAnalyticsDto {
                version: TARGET_ANALYTICS_VERSION,
                // The last run failed, an earlier publication still counts.
                success: false,
                updated_at,
                published_at,
                took_secs: 15,
                inputs: vec!["p1".into()],
                live: ClusterAnalytics { count: live, groups: 10, input_count: 120 },
                vod: ClusterAnalytics { count: movies, groups: 5, input_count: 60 },
                series: ClusterAnalytics { count: series, groups: 2, input_count: 25 },
                episodes: Some(400),
                episodes_complete: true,
                catchup_channels: 10,
                catchup_max_days: Some(7),
                catchup: None,
                top_live_groups: Vec::new(),
                epg: None,
            }
        };
        let entries = vec![
            Rc::new(UiTargetAnalyticsEntry::from(TargetAnalyticsEntryDto {
                target_id: 7,
                name: "alpha".into(),
                outputs: Vec::new(),
                next_scheduled: None,
                analytics: Some(analytics(100, 50, 20, 1_700_000_600, Some(1_700_000_000))),
            })),
            Rc::new(UiTargetAnalyticsEntry::from(TargetAnalyticsEntryDto {
                target_id: 9,
                name: "beta".into(),
                outputs: Vec::new(),
                next_scheduled: None,
                analytics: None,
            })),
            Rc::new(UiTargetAnalyticsEntry::from(TargetAnalyticsEntryDto {
                target_id: 3,
                name: "gamma".into(),
                outputs: Vec::new(),
                next_scheduled: None,
                analytics: Some(analytics(0, 1, 2, 1_700_003_600, Some(1_700_003_600))),
            })),
            Rc::new(UiTargetAnalyticsEntry::from(TargetAnalyticsEntryDto {
                target_id: 11,
                name: "delta".into(),
                outputs: Vec::new(),
                next_scheduled: None,
                analytics: Some(analytics(9, 9, 9, 1_700_007_200, None)),
            })),
        ];

        let figures = published_target_figures(&entries);

        assert_eq!(figures.len(), 2, "a target without published figures shows nothing");
        assert_eq!(figures[0].target_id, 7);
        assert_eq!(figures[0].name, "alpha");
        assert_eq!(figures[0].live, 100);
        assert_eq!(figures[0].movies, 50);
        assert_eq!(figures[0].series, 20);
        assert_eq!(figures[0].published_at, 1_700_000_000);
        assert_eq!(figures[1].target_id, 3);
        assert_eq!(figures[1].name, "gamma");
        assert_eq!(figures[1].live, 0);
        assert_eq!(figures[1].movies, 1);
        assert_eq!(figures[1].series, 2);
        assert_eq!(figures[1].published_at, 1_700_003_600);
        assert_eq!(published_target_figures(&[]).len(), 0);
    }

    #[test]
    fn published_figures_reload_when_they_can_have_changed() {
        use super::{published_figures_reload_event, ConfigType};
        use shared::model::{PlaylistUpdateRunStateEvent, PlaylistUpdateState};

        assert!(published_figures_reload_event(&EventMessage::PlaylistUpdate(
            PlaylistUpdateRunStateEvent::correlated("r1".into(), 42.into(), PlaylistUpdateState::Success)
        )));
        assert!(published_figures_reload_event(&EventMessage::WebSocketStatus(true)));
        assert!(published_figures_reload_event(&EventMessage::ConfigChange(ConfigType::Sources)));
        assert!(!published_figures_reload_event(&EventMessage::WebSocketStatus(false)));
        assert!(!published_figures_reload_event(&EventMessage::ConfigChange(ConfigType::ApiProxy)));
        assert!(!published_figures_reload_event(&EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
            summary: LibraryScanSummary {
                status: LibraryScanSummaryStatus::Success,
                message: "done".to_string(),
                result: None,
            },
        })));

        let source = include_str!("playlist_update_view.rs").split("#[cfg(test)]").next().unwrap();
        assert!(source.contains("services.playlist.get_target_analytics().await"));
        assert!(source.contains("Permission::PlaylistRead"));
        assert!(source.contains("set_location_hash(ViewType::PlaylistStats.as_str())"));
    }

    #[test]
    fn imdb_conflict_feedback_distinguishes_cancelled_and_expired_from_already_running() {
        assert_eq!(
            ImdbConflictFeedback::from_message("Configuration conflict (409)").i18n_key(),
            "MESSAGES.IMDB.ALREADY_RUNNING"
        );
        assert_eq!(
            ImdbConflictFeedback::from_message("IMDb ratings update was cancelled").i18n_key(),
            "MESSAGES.IMDB.CANCELLED"
        );
        assert_eq!(
            ImdbConflictFeedback::from_message("IMDb ratings update expired while waiting").i18n_key(),
            "MESSAGES.IMDB.EXPIRED"
        );
    }
}
