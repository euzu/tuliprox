//! The metadata queue page: queue statistics, filters, and the paged
//! queue entries with delete, ignore, and pause actions. Readers see the
//! list and statistics; actions need `PlaylistWrite` and stay hidden
//! without it. The page re-reads on the queue change event, coalesced,
//! and a generation guard drops stale answers.

use super::format::{
    actions_visible, bulk_actions_enabled, bulk_bar_visible, bump_reload_tick, clamped_page, displayed_selected_count,
    format_age_secs, format_enqueued_age, input_is_paused, kind_label_key, pause_input_target as pause_input_for,
    pause_type_target as pause_type_for, row_actions, selector_dto, server_count_after_failed_count,
    server_count_at_count_start, stable_queue_entry_key, ListingCoalescer, ListingStart, RowAction,
};
use crate::{
    app::components::{
        define_table_columns, selection_first_owned, BulkActionBar, DropDownIconButton, DropDownOption,
        DropDownSelection, FieldLabel, KpiCard, LoadingIndicator, PageHeader, PagedTable, RegexSelectField,
        RegexSelectValue, Select, Selection, SelectionPageCheckbox, SelectionRowCheckbox, TableDefinition, TextButton,
        ToggleSwitch,
    },
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    model::{format_number, t_fmt, EventMessage},
    services::{kind_from_wire_name, kind_wire_name, regex_target_from_wire_name, MetadataQueueService},
};
use gloo_timers::callback::Timeout;
use log::error;
use shared::{
    model::{
        MetadataQueueEntryDto, MetadataQueueFilterDto, MetadataQueueKindDto, MetadataQueueListQueryDto,
        MetadataQueueListResponseDto, MetadataQueuePauseRequestDto, MetadataQueuePauseScopeDto,
        MetadataQueueSelectorDto, MetadataQueueStatsDto, Permission,
    },
    utils::current_time_secs,
};
use std::{
    collections::{BTreeSet, HashSet},
    rc::Rc,
};
use yew::{platform::spawn_local, prelude::*};

define_table_columns! {
    enum MetadataQueueColumn {
        Actions => ("metadata-queue-actions", "TABLE_COLUMNS.ACTIONS") { can_hide: false, content: false },
        Select => ("metadata-queue-select", "TABLE_COLUMNS.SELECT") { can_hide: false },
        EntryType => ("metadata-queue-type", "LABEL.METADATA_QUEUE_COL_TYPE") { can_hide: false },
        Input => ("metadata-queue-input", "LABEL.INPUT") { can_hide: false },
        Title => ("metadata-queue-title", "LABEL.TITLE") { can_hide: false },
        Group => ("metadata-queue-group", "LABEL.GROUP"),
        Tmdb => ("metadata-queue-tmdb", "LABEL.TMDB"),
        Enqueued => ("metadata-queue-enqueued", "LABEL.METADATA_QUEUE_COL_ENQUEUED"),
    }
}

const QUEUE_KINDS: [MetadataQueueKindDto; 6] = [
    MetadataQueueKindDto::ResolveVod,
    MetadataQueueKindDto::ResolveSeries,
    MetadataQueueKindDto::ProbeLive,
    MetadataQueueKindDto::ProbeVod,
    MetadataQueueKindDto::ProbeSeries,
    MetadataQueueKindDto::Sampling,
];

fn count_text(value: u64) -> String { format_number(usize::try_from(value).unwrap_or(usize::MAX)) }

/// Whether the shown response belongs to the active filter. While a
/// fetch for a new filter runs, the table still shows the previous
/// answer, and selection must not act on it as the new query.
fn query_is_current(shown: Option<&MetadataQueueFilterDto>, current: &MetadataQueueFilterDto) -> bool {
    shown.is_some_and(|shown| shown == current)
}

/// Whether a failed first listing shows its error instead of the
/// loading spinner: the request settled, so spinning misleads.
fn shows_load_error(fetch_failed: bool, has_data: bool) -> bool { fetch_failed && !has_data }

/// Whether a failed refresh banners over the current listing, which
/// stays readable and keeps its query identity.
fn shows_refresh_error(fetch_failed: bool, has_data: bool) -> bool { fetch_failed && has_data }

fn new_queue_selection() -> Selection<String, MetadataQueueFilterDto> {
    Selection::with_stable_key(|id: &String| stable_queue_entry_key(id))
}

/// Drops exclusions only when the fetched page holds every match of the
/// query. Absence from one page proves nothing: the entry may sit on
/// another page of the same filtered queue.
fn prune_exclusions_for_page(
    selection: &mut Selection<String, MetadataQueueFilterDto>,
    page_ids: &[String],
    total_items: u64,
) -> bool {
    if u64::try_from(page_ids.len()).unwrap_or(u64::MAX) < total_items {
        return false;
    }
    selection.retain_exclusions(page_ids)
}

/// Clears a selection for a filter change in place, so the revision
/// advances instead of restarting at zero under an outstanding action.
fn cleared_queue_selection(
    current: &Selection<String, MetadataQueueFilterDto>,
) -> Selection<String, MetadataQueueFilterDto> {
    let mut next = current.clone();
    next.clear();
    next
}

/// Selection held by a reducer, so async completions dispatch against the
/// current selection instead of the value captured at submit time.
#[derive(Clone)]
struct QueueSelection {
    selection: Selection<String, MetadataQueueFilterDto>,
}

impl Default for QueueSelection {
    fn default() -> Self { Self { selection: new_queue_selection() } }
}

enum QueueSelectionAction {
    Toggle(String),
    TogglePage { page_ids: Vec<String>, want_selected: bool },
    SelectAllMatches(MetadataQueueFilterDto),
    Clear,
    PruneExclusions { page_ids: Vec<String>, total_items: u64 },
    ClearIfRevision(u64),
}

impl Reducible for QueueSelection {
    type Action = QueueSelectionAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        match action {
            QueueSelectionAction::Toggle(id) => {
                let mut next = self.selection.clone();
                next.toggle(id);
                Rc::new(Self { selection: next })
            }
            QueueSelectionAction::TogglePage { page_ids, want_selected } => {
                if self.selection.page_all_selected(&page_ids) == want_selected {
                    return self;
                }
                let mut next = self.selection.clone();
                next.toggle_page(&page_ids);
                Rc::new(Self { selection: next })
            }
            QueueSelectionAction::SelectAllMatches(filter) => {
                let mut next = self.selection.clone();
                next.select_all_matches(filter);
                Rc::new(Self { selection: next })
            }
            QueueSelectionAction::Clear => Rc::new(Self { selection: cleared_queue_selection(&self.selection) }),
            QueueSelectionAction::PruneExclusions { page_ids, total_items } => {
                let mut next = self.selection.clone();
                if prune_exclusions_for_page(&mut next, &page_ids, total_items) {
                    Rc::new(Self { selection: next })
                } else {
                    self
                }
            }
            QueueSelectionAction::ClearIfRevision(revision) => {
                let mut next = self.selection.clone();
                if next.clear_if_revision(revision) {
                    Rc::new(Self { selection: next })
                } else {
                    self
                }
            }
        }
    }
}

fn row_action_label_key(action: RowAction) -> &'static str {
    match action {
        RowAction::Delete => "LABEL.DELETE",
        RowAction::Ignore => "LABEL.METADATA_QUEUE_IGNORE",
        RowAction::PauseInput => "LABEL.METADATA_QUEUE_PAUSE_INPUT",
        RowAction::ResumeInput => "LABEL.METADATA_QUEUE_RESUME_INPUT",
    }
}

fn any_paused(stats: &MetadataQueueStatsDto) -> bool {
    stats.pause.global_paused || !stats.pause.paused_types.is_empty() || !stats.pause.paused_inputs.is_empty()
}

/// The statistics strip: pending per kind, rate, errors, oldest age, and
/// the pause state. Pauses are runtime state; the note under the strip
/// says they end on restart.
fn stats_header(stats: &MetadataQueueStatsDto, translate: &YewI18n) -> Html {
    let pending_subtext = stats
        .pending_by_kind
        .iter()
        .map(|kind| format!("{} {}", translate.t(kind_label_key(kind.entry_type)), count_text(kind.count)))
        .collect::<Vec<_>>()
        .join(" · ");
    let pause_subtext = {
        let mut parts: Vec<String> = Vec::new();
        if stats.pause.global_paused {
            parts.push(translate.t("LABEL.METADATA_QUEUE_PAUSE_GLOBAL"));
        }
        parts.extend(stats.pause.paused_types.iter().map(|kind| translate.t(kind_label_key(*kind))));
        parts.extend(stats.pause.paused_inputs.iter().cloned());
        parts.join(" · ")
    };
    let paused = any_paused(stats);
    html! {
        <>
            <div class="tp__metadata-queue__kpis">
                <KpiCard label={translate.t("LABEL.METADATA_QUEUE_PENDING")} value={count_text(stats.pending_total)}
                    subtext={Some(pending_subtext)} color_var="--metadata-queue-pending-color" />
                <KpiCard label={translate.t("LABEL.METADATA_QUEUE_RATE_PER_MINUTE")} value={count_text(stats.rate_per_minute)}
                    subtext={Some(t_fmt(translate, "LABEL.METADATA_QUEUE_PROCESSED_COUNT", &[("count", &count_text(stats.processed_total))]))}
                    color_var="--metadata-queue-rate-color" />
                <KpiCard label={translate.t("LABEL.METADATA_QUEUE_ERRORS_LAST_HOUR")} value={count_text(stats.errors_last_hour)}
                    subtext={Some(t_fmt(translate, "LABEL.METADATA_QUEUE_FAILED_COUNT", &[("count", &count_text(stats.failed_total))]))}
                    color_var="--metadata-queue-error-color" />
                <KpiCard label={translate.t("LABEL.METADATA_QUEUE_OLDEST")}
                    value={stats.oldest_pending_age_secs.map(format_age_secs).unwrap_or_else(|| "-".to_string())}
                    color_var="--metadata-queue-oldest-color" />
                <KpiCard label={translate.t("LABEL.METADATA_QUEUE_PAUSE_STATE")}
                    value={translate.t(if paused { "LABEL.METADATA_QUEUE_PAUSED" } else { "LABEL.METADATA_QUEUE_RUNNING" })}
                    subtext={Some(pause_subtext)} color_var="--metadata-queue-pause-color" />
            </div>
            <p class="tp__metadata-queue__note">{ translate.t("LABEL.METADATA_QUEUE_PAUSE_NOTE") }</p>
        </>
    }
}

#[component]
pub fn MetadataQueueView() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let can_write = services.auth.has_permission(Permission::PlaylistWrite);

    let filter = use_state(MetadataQueueFilterDto::default);
    let regex_pattern = use_state(String::new);
    let regex_target = use_state(|| "title".to_string());
    let page = use_state(|| 1u32);
    let page_size = use_state(|| 25u16);
    let data = use_state(|| None::<Rc<MetadataQueueListResponseDto>>);
    let data_filter = use_state(|| None::<MetadataQueueFilterDto>);
    let fetch_failed = use_state(|| false);
    let selection = use_reducer(QueueSelection::default);
    let selection_dispatcher = selection.dispatcher();
    let reload_tick = use_state(|| 0u32);
    let reload_counter = use_mut_ref(|| 0u32);
    let listing = use_mut_ref(ListingCoalescer::default);
    let server_selected_count = use_state(|| None::<u64>);
    let counted_selector = use_mut_ref(|| None::<MetadataQueueSelectorDto>);
    let count_generation = use_mut_ref(|| 0u64);
    let count_timer = use_mut_ref(|| None::<Timeout>);

    // Reading a page: the filter, page and reload tick drive the effect.
    // A reload tick for the in-flight query queues one refresh behind
    // it instead of superseding it, so a slow listing still applies
    // under a steady queue-change stream. A changed query supersedes
    // under a new generation, and the generation drops stale answers.
    {
        let data = data.clone();
        let data_filter = data_filter.clone();
        let fetch_failed = fetch_failed.clone();
        let selection_dispatcher = selection_dispatcher.clone();
        let listing = listing.clone();
        let reload_tick = reload_tick.clone();
        let reload_counter = reload_counter.clone();
        use_effect_with(
            ((*filter).clone(), *page, *page_size, *reload_tick),
            move |(current_filter, current_page, current_page_size, _tick)| {
                let query = MetadataQueueListQueryDto {
                    page: *current_page,
                    page_size: *current_page_size,
                    filter: current_filter.clone(),
                };
                if let ListingStart::Start(generation) = listing.borrow_mut().on_request(query.clone()) {
                    let data = data.clone();
                    let data_filter = data_filter.clone();
                    let fetch_failed = fetch_failed.clone();
                    let selection_dispatcher = selection_dispatcher.clone();
                    let listing = listing.clone();
                    let reload_tick = reload_tick.clone();
                    let reload_counter = reload_counter.clone();
                    spawn_local(async move {
                        let result = MetadataQueueService::fetch_page(&query).await;
                        let refresh = listing.borrow_mut().on_settled(generation);
                        if generation != listing.borrow().generation() {
                            return;
                        }
                        match result {
                            Ok(response) => {
                                let page_ids: Vec<String> =
                                    response.page.items.iter().map(|item| item.id.clone()).collect();
                                selection_dispatcher.dispatch(QueueSelectionAction::PruneExclusions {
                                    page_ids,
                                    total_items: response.page.total_items,
                                });
                                data_filter.set(Some(query.filter.clone()));
                                fetch_failed.set(false);
                                data.set(Some(Rc::new(response)));
                            }
                            Err(err) => {
                                error!("Failed to fetch the metadata queue: {err}");
                                fetch_failed.set(true);
                            }
                        }
                        if refresh {
                            let tick = bump_reload_tick(&mut reload_counter.borrow_mut());
                            reload_tick.set(tick);
                        }
                    });
                }
                || ()
            },
        );
    }

    // A shrunk page count pulls the current page back instead of
    // stranding the view on an empty page.
    {
        let page = page.clone();
        let data = data.clone();
        use_effect_with(data.as_ref().map(|response| response.page.total_pages), move |total_pages| {
            if let Some(total_pages) = *total_pages {
                let clamped = clamped_page(*page, total_pages);
                if clamped != *page {
                    page.set(clamped);
                }
            }
            || ()
        });
    }

    // Queue changes re-read the page, coalesced like a burst of events.
    // The tick comes from a mutable counter, never from a value captured
    // when this effect was created.
    {
        let services = services.clone();
        let reload_tick = reload_tick.clone();
        let reload_counter = reload_counter.clone();
        let pending = use_mut_ref(|| false);
        let coalesce_timer = use_mut_ref(|| None::<Timeout>);
        use_effect_with((), move |()| {
            let schedule = {
                let reload_tick = reload_tick.clone();
                let reload_counter = reload_counter.clone();
                let pending = pending.clone();
                let coalesce_timer = coalesce_timer.clone();
                move || {
                    if std::mem::replace(&mut *pending.borrow_mut(), true) {
                        return;
                    }
                    let reload_tick = reload_tick.clone();
                    let reload_counter = reload_counter.clone();
                    let pending = pending.clone();
                    *coalesce_timer.borrow_mut() = Some(Timeout::new(300, move || {
                        *pending.borrow_mut() = false;
                        let tick = bump_reload_tick(&mut reload_counter.borrow_mut());
                        reload_tick.set(tick);
                    }));
                }
            };
            let subscription = services.event.subscribe(move |message| {
                if matches!(message, EventMessage::MetadataQueueChanged | EventMessage::WebSocketStatus(true)) {
                    schedule();
                }
            });
            move || {
                coalesce_timer.borrow_mut().take();
                services.event.unsubscribe(subscription);
            }
        });
    }

    let apply_filter = {
        let filter = filter.clone();
        let page = page.clone();
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |next: MetadataQueueFilterDto| {
            filter.set(next);
            page.set(1);
            selection_dispatcher.dispatch(QueueSelectionAction::Clear);
        })
    };

    let reload_now = {
        let reload_tick = reload_tick.clone();
        let reload_counter = reload_counter.clone();
        Callback::from(move |()| {
            let tick = bump_reload_tick(&mut reload_counter.borrow_mut());
            reload_tick.set(tick);
        })
    };

    let on_input_select = {
        let filter = filter.clone();
        let apply_filter = apply_filter.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            let Some(id) = selection_first_owned(selection) else { return };
            let mut next = (*filter).clone();
            next.input = (!id.is_empty()).then_some(id);
            apply_filter.emit(next);
        })
    };

    let on_type_select = {
        let filter = filter.clone();
        let apply_filter = apply_filter.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            let Some(id) = selection_first_owned(selection) else { return };
            let mut next = (*filter).clone();
            next.entry_type = if id.is_empty() { None } else { kind_from_wire_name(&id) };
            apply_filter.emit(next);
        })
    };

    let on_tmdb_toggle = {
        let filter = filter.clone();
        let apply_filter = apply_filter.clone();
        Callback::from(move |tmdb: bool| {
            let mut next = (*filter).clone();
            next.tmdb = tmdb;
            apply_filter.emit(next);
        })
    };

    let on_regex_change = {
        let regex_pattern = regex_pattern.clone();
        let regex_target = regex_target.clone();
        let filter = filter.clone();
        let apply_filter = apply_filter.clone();
        Callback::from(move |value: RegexSelectValue| {
            regex_pattern.set(value.pattern.clone());
            regex_target.set(value.target.clone());
            // An invalid pattern shows its error in the field and keeps
            // the last valid filter in effect.
            if crate::app::components::regex_validation_error(&value.pattern).is_none() {
                let mut next = (*filter).clone();
                next.regex = (!value.pattern.is_empty()).then_some(value.pattern);
                next.regex_target = regex_target_from_wire_name(&value.target).unwrap_or_default();
                apply_filter.emit(next);
            }
        })
    };

    let current_selection = selection.selection.clone();

    // The filter-mode count comes from the server, debounced and
    // generation guarded. It re-reads when the selection, its
    // exclusions or the queue change. A new selector clears the
    // stored count at count start, so the client estimate shows
    // meanwhile and a failed request leaves no stale value.
    {
        let count_query_current = query_is_current((*data_filter).as_ref(), &filter);
        let count_selector = if count_query_current && current_selection.is_all_matches() {
            Some(selector_dto(&current_selection, &filter))
        } else {
            None
        };
        let server_selected_count = server_selected_count.clone();
        let counted_selector = counted_selector.clone();
        let count_generation = count_generation.clone();
        let count_timer = count_timer.clone();
        use_effect_with((count_selector, *reload_tick), move |(selector, _tick)| {
            let generation = {
                let mut current = count_generation.borrow_mut();
                *current += 1;
                *current
            };
            *count_timer.borrow_mut() = None;
            let stored_count = server_count_at_count_start(
                (*counted_selector.borrow()).as_ref(),
                selector.as_ref(),
                *server_selected_count,
            );
            *counted_selector.borrow_mut() = selector.clone();
            server_selected_count.set(stored_count);
            if let Some(selector) = selector.clone() {
                let server_selected_count = server_selected_count.clone();
                let count_generation = count_generation.clone();
                *count_timer.borrow_mut() = Some(Timeout::new(300, move || {
                    spawn_local(async move {
                        match MetadataQueueService::count(&selector).await {
                            Ok(result) => {
                                if generation == *count_generation.borrow() {
                                    server_selected_count.set(Some(result.matched));
                                }
                            }
                            Err(err) => {
                                error!("Failed to count the metadata queue selection: {err}");
                                let is_current = generation == *count_generation.borrow();
                                if let Some(stored) = server_count_after_failed_count(is_current) {
                                    server_selected_count.set(stored);
                                }
                            }
                        }
                    });
                }));
            }
            let count_timer = count_timer.clone();
            move || {
                count_timer.borrow_mut().take();
            }
        });
    }

    let clear_selection = {
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |()| {
            selection_dispatcher.dispatch(QueueSelectionAction::Clear);
        })
    };

    // One entry action: delete or ignore by id, or pause and resume its
    // input. The result line shows matched and skipped counts.
    let on_row_action = {
        let services = services.clone();
        let translate = translate.clone();
        let submitted_selection = current_selection.clone();
        let selection_dispatcher = selection_dispatcher.clone();
        let reload_now = reload_now.clone();
        Callback::from(move |(entry, action): (Rc<MetadataQueueEntryDto>, RowAction)| {
            let submitted_revision = submitted_selection.revision();
            let services = services.clone();
            let translate = translate.clone();
            let selection_dispatcher = selection_dispatcher.clone();
            let reload_now = reload_now.clone();
            spawn_local(async move {
                match action {
                    RowAction::Delete | RowAction::Ignore => {
                        let selector = MetadataQueueSelectorDto::Ids { ids: vec![entry.id.clone()] };
                        let result = if action == RowAction::Delete {
                            MetadataQueueService::delete(&selector).await
                        } else {
                            MetadataQueueService::ignore(&selector).await
                        };
                        match result {
                            Ok(result) => {
                                services.toastr.success(t_fmt(
                                    &translate,
                                    "LABEL.METADATA_QUEUE_ACTION_DONE",
                                    &[
                                        ("matched", &result.matched.to_string()),
                                        ("skipped", &result.skipped.to_string()),
                                    ],
                                ));
                                selection_dispatcher
                                    .dispatch(QueueSelectionAction::ClearIfRevision(submitted_revision));
                                reload_now.emit(());
                            }
                            Err(err) => {
                                error!("Failed to run a metadata queue action: {err}");
                                services.toastr.error(translate.t("LABEL.METADATA_QUEUE_ACTION_FAILED"));
                            }
                        }
                    }
                    RowAction::PauseInput | RowAction::ResumeInput => {
                        let paused = action == RowAction::PauseInput;
                        let request = MetadataQueuePauseRequestDto {
                            scope: MetadataQueuePauseScopeDto::Input,
                            entry_type: None,
                            input: Some(entry.input.clone()),
                            paused,
                        };
                        match MetadataQueueService::pause(&request).await {
                            Ok(_) => {
                                services.toastr.success(translate.t(if paused {
                                    "LABEL.METADATA_QUEUE_PAUSED"
                                } else {
                                    "LABEL.METADATA_QUEUE_RUNNING"
                                }));
                                reload_now.emit(());
                            }
                            Err(err) => {
                                error!("Failed to pause a metadata queue input: {err}");
                                services.toastr.error(translate.t("LABEL.METADATA_QUEUE_ACTION_FAILED"));
                            }
                        }
                    }
                }
            });
        })
    };

    let entries: Vec<Rc<MetadataQueueEntryDto>> = data
        .as_ref()
        .map(|response| response.page.items.iter().map(|entry| Rc::new(entry.clone())).collect())
        .unwrap_or_default();
    let page_ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    let total_matches = data.as_ref().map_or(0, |response| response.page.total_items);
    let selected_count = displayed_selected_count(&current_selection, &filter, *server_selected_count, total_matches);
    let query_current = query_is_current((*data_filter).as_ref(), &filter);

    // Bulk delete and ignore act on the current selection target.
    let on_bulk_action = {
        let services = services.clone();
        let translate = translate.clone();
        let submitted_selection = current_selection.clone();
        let submitted_filter = (*filter).clone();
        let selection_dispatcher = selection_dispatcher.clone();
        let reload_now = reload_now.clone();
        Callback::from(move |name: String| {
            if !query_current {
                return;
            }
            let ignore = name == "bulk_ignore";
            let submitted_revision = submitted_selection.revision();
            let selector = selector_dto(&submitted_selection, &submitted_filter);
            let services = services.clone();
            let translate = translate.clone();
            let selection_dispatcher = selection_dispatcher.clone();
            let reload_now = reload_now.clone();
            spawn_local(async move {
                let result = if ignore {
                    MetadataQueueService::ignore(&selector).await
                } else {
                    MetadataQueueService::delete(&selector).await
                };
                match result {
                    Ok(result) => {
                        services.toastr.success(t_fmt(
                            &translate,
                            "LABEL.METADATA_QUEUE_ACTION_DONE",
                            &[("matched", &result.matched.to_string()), ("skipped", &result.skipped.to_string())],
                        ));
                        selection_dispatcher.dispatch(QueueSelectionAction::ClearIfRevision(submitted_revision));
                        reload_now.emit(());
                    }
                    Err(err) => {
                        error!("Failed to run a metadata queue bulk action: {err}");
                        services.toastr.error(translate.t("LABEL.METADATA_QUEUE_ACTION_FAILED"));
                    }
                }
            });
        })
    };

    // The type and input a per-type or per-input pause acts on: the
    // filter first, else the one value every selected row shares. A
    // mixed selection leaves the item disabled.
    let pause_type_target = pause_type_for(filter.entry_type, &current_selection, &entries);
    let pause_input_target = pause_input_for(filter.input.as_deref(), &current_selection, &entries);

    let on_bulk_pause = {
        let services = services.clone();
        let translate = translate.clone();
        let reload_now = reload_now.clone();
        let pause_input_target = pause_input_target.clone();
        Callback::from(move |(_name, picked): (String, DropDownSelection)| {
            let Some(id) = selection_first_owned(picked) else { return };
            let paused = id.starts_with("pause_");
            let request = match id.as_str() {
                "pause_global" | "resume_global" => MetadataQueuePauseRequestDto {
                    scope: MetadataQueuePauseScopeDto::Global,
                    entry_type: None,
                    input: None,
                    paused,
                },
                "pause_type" | "resume_type" => {
                    let Some(entry_type) = pause_type_target else { return };
                    MetadataQueuePauseRequestDto {
                        scope: MetadataQueuePauseScopeDto::Type,
                        entry_type: Some(entry_type),
                        input: None,
                        paused,
                    }
                }
                "pause_input" | "resume_input" => {
                    let Some(input) = pause_input_target.clone() else { return };
                    MetadataQueuePauseRequestDto {
                        scope: MetadataQueuePauseScopeDto::Input,
                        entry_type: None,
                        input: Some(input),
                        paused,
                    }
                }
                _ => return,
            };
            let services = services.clone();
            let translate = translate.clone();
            let reload_now = reload_now.clone();
            spawn_local(async move {
                match MetadataQueueService::pause(&request).await {
                    Ok(_) => {
                        services.toastr.success(translate.t(if paused {
                            "LABEL.METADATA_QUEUE_PAUSED"
                        } else {
                            "LABEL.METADATA_QUEUE_RUNNING"
                        }));
                        reload_now.emit(());
                    }
                    Err(err) => {
                        error!("Failed to change a metadata queue pause: {err}");
                        services.toastr.error(translate.t("LABEL.METADATA_QUEUE_ACTION_FAILED"));
                    }
                }
            });
        })
    };

    let title = translate.t("LABEL.METADATA_QUEUE");

    let retry_now = {
        let reload_now = reload_now.clone();
        Callback::from(move |_: String| reload_now.emit(()))
    };

    let Some(current) = data.as_ref() else {
        if shows_load_error(*fetch_failed, false) {
            return html! {
                <div class="tp__metadata-queue">
                    <PageHeader title={title} />
                    <div class="tp__metadata-queue__note" role="alert">
                        <span>{ translate.t("LABEL.METADATA_QUEUE_LOAD_FAILED") }</span>
                        { " " }
                        <TextButton name="metadata_queue_retry" icon="Refresh"
                            title={translate.t("LABEL.RETRY")} onclick={retry_now.clone()} />
                    </div>
                </div>
            };
        }
        return html! {
            <div class="tp__metadata-queue">
                <PageHeader title={title} />
                <LoadingIndicator loading={true} />
            </div>
        };
    };
    let response = (**current).clone();
    let stats = response.stats.clone();
    let paused_inputs = stats.pause.paused_inputs.clone();
    let now = i64::try_from(current_time_secs()).unwrap_or(i64::MAX);

    let on_toggle_row = {
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |id: String| {
            if !query_current {
                return;
            }
            selection_dispatcher.dispatch(QueueSelectionAction::Toggle(id));
        })
    };
    let on_select_page = {
        let selection_dispatcher = selection_dispatcher.clone();
        let page_ids = page_ids.clone();
        Callback::from(move |want_selected: bool| {
            if !query_current {
                return;
            }
            selection_dispatcher
                .dispatch(QueueSelectionAction::TogglePage { page_ids: page_ids.clone(), want_selected });
        })
    };

    let render_header_cell = {
        let translate = translate.clone();
        let page_ids = page_ids.clone();
        let current_selection = current_selection.clone();
        let on_select_page = on_select_page.clone();
        Callback::<usize, Html>::from(move |col: usize| match MetadataQueueColumn::from_index(col) {
            Some(MetadataQueueColumn::Actions) => html! {},
            Some(MetadataQueueColumn::Select) => html! {
                <SelectionPageCheckbox checked={current_selection.page_all_selected(&page_ids)}
                    disabled={!query_current}
                    aria_label={Some(translate.t("LABEL.SELECT_ALL"))} on_select_page={on_select_page.clone()} />
            },
            Some(column) => html! { <span>{ translate.t(column.header_label()) }</span> },
            None => html! {},
        })
    };

    let render_data_cell = {
        let translate = translate.clone();
        let current_selection = current_selection.clone();
        let paused_inputs = paused_inputs.clone();
        let on_row_action = on_row_action.clone();
        let on_toggle_row = on_toggle_row.clone();
        Callback::<(usize, usize, Rc<MetadataQueueEntryDto>), Html>::from(
            move |(_row, col, entry): (usize, usize, Rc<MetadataQueueEntryDto>)| match MetadataQueueColumn::from_index(
                col,
            ) {
                Some(MetadataQueueColumn::Actions) => {
                    let actions = if query_current {
                        row_actions(entry.entry_type, can_write, input_is_paused(&entry, &paused_inputs))
                    } else {
                        Vec::new()
                    };
                    if actions.is_empty() {
                        html! {}
                    } else {
                        let options = Rc::new(
                            actions
                                .iter()
                                .map(|action| {
                                    DropDownOption::new(
                                        action.menu_id(),
                                        html! { translate.t(row_action_label_key(*action)) },
                                        false,
                                    )
                                })
                                .collect::<Vec<_>>(),
                        );
                        let entry_for_menu = entry.clone();
                        let on_row_action = on_row_action.clone();
                        let on_select = Callback::from(move |(_name, picked): (String, DropDownSelection)| {
                            if let Some(id) = selection_first_owned(picked) {
                                if let Some(action) = RowAction::from_menu_id(&id) {
                                    on_row_action.emit((entry_for_menu.clone(), action));
                                }
                            }
                        });
                        html! {
                            <DropDownIconButton name={format!("metadata-queue-actions-{}", entry.id)}
                                icon="Popup" aria_label={Some(translate.t("LABEL.ACTIONS"))}
                                options={options} on_select={on_select} />
                        }
                    }
                }
                Some(MetadataQueueColumn::Select) => html! {
                    <SelectionRowCheckbox<String> id={entry.id.clone()} checked={current_selection.is_selected(&entry.id)}
                        disabled={!query_current}
                        aria_label={Some(translate.t("LABEL.SELECTED"))} on_toggle={on_toggle_row.clone()} />
                },
                Some(MetadataQueueColumn::EntryType) => {
                    html! { <span>{ translate.t(kind_label_key(entry.entry_type)) }</span> }
                }
                Some(MetadataQueueColumn::Input) => html! { <span>{ &entry.input }</span> },
                Some(MetadataQueueColumn::Title) => {
                    html! { <span>{ entry.title.as_deref().unwrap_or("-") }</span> }
                }
                Some(MetadataQueueColumn::Group) => {
                    html! { <span>{ entry.group.as_deref().unwrap_or("-") }</span> }
                }
                Some(MetadataQueueColumn::Tmdb) => html! { <span>{ if entry.tmdb { "TMDB" } else { "-" } }</span> },
                Some(MetadataQueueColumn::Enqueued) => {
                    html! { <span>{ format_enqueued_age(entry.enqueued_at, now) }</span> }
                }
                None => html! {},
            },
        )
    };

    let definition = Rc::new(TableDefinition::<MetadataQueueEntryDto> {
        table_id: "metadata_queue.entries".into(),
        columns: Rc::new(MetadataQueueColumn::columns()),
        row_key: Callback::from(|(_index, entry): (usize, Rc<MetadataQueueEntryDto>)| entry.id.clone().into()),
        items: if entries.is_empty() { None } else { Some(Rc::new(entries.clone())) },
        on_sort: Callback::noop(),
        render_header_cell,
        render_data_cell,
    });

    let on_page_change = {
        let page = page.clone();
        Callback::from(move |next_page: u32| page.set(next_page.max(1)))
    };
    let on_page_size_change = {
        let page = page.clone();
        let page_size = page_size.clone();
        Callback::from(move |next_size: u16| {
            page_size.set(next_size);
            page.set(1);
        })
    };

    let input_options = Rc::new({
        // The queue can still hold entries of an input that is no longer configured.
        let mut names: BTreeSet<String> = entries.iter().map(|entry| entry.input.clone()).collect();
        names.extend(stats.pending_inputs.iter().cloned());
        names.extend(filter.input.clone());
        if let Some(config) = services.config.server_config.borrow().as_ref() {
            names.extend(config.sources.inputs.iter().map(|input| input.name.to_string()));
        }
        let mut options = vec![DropDownOption::new(
            "",
            html! { translate.t("LABEL.METADATA_QUEUE_ALL_INPUTS") },
            filter.input.is_none(),
        )];
        options.extend(names.into_iter().map(|name| {
            let selected = filter.input.as_deref() == Some(name.as_str());
            DropDownOption::new(&name, html! { name.clone() }, selected)
        }));
        options
    });
    let type_options = Rc::new({
        let mut options = vec![DropDownOption::new(
            "",
            html! { translate.t("LABEL.METADATA_QUEUE_ALL_TYPES") },
            filter.entry_type.is_none(),
        )];
        options.extend(QUEUE_KINDS.iter().map(|kind| {
            DropDownOption::new(
                kind_wire_name(*kind),
                html! { translate.t(kind_label_key(*kind)) },
                filter.entry_type == Some(*kind),
            )
        }));
        options
    });
    let regex_targets = Rc::new(vec![
        DropDownOption::new("title", html! { translate.t("LABEL.TITLE") }, *regex_target == "title"),
        DropDownOption::new("input", html! { translate.t("LABEL.INPUT") }, *regex_target == "input"),
        DropDownOption::new("group", html! { translate.t("LABEL.GROUP") }, *regex_target == "group"),
    ]);

    let select_all_label =
        if !current_selection.is_all_matches() && selected_count > 0 && total_matches > selected_count {
            Some(t_fmt(&translate, "LABEL.METADATA_QUEUE_SELECT_ALL_MATCHES", &[("count", &count_text(total_matches))]))
        } else {
            None
        };
    let on_select_all_matches = {
        let selection_dispatcher = selection_dispatcher.clone();
        let filter = filter.clone();
        Callback::from(move |()| {
            if !query_current {
                return;
            }
            selection_dispatcher.dispatch(QueueSelectionAction::SelectAllMatches((*filter).clone()));
        })
    };
    let pause_disabled_ids = {
        let mut disabled = HashSet::new();
        if pause_type_target.is_none() {
            disabled.insert("pause_type".to_string());
            disabled.insert("resume_type".to_string());
        }
        if pause_input_target.is_none() {
            disabled.insert("pause_input".to_string());
            disabled.insert("resume_input".to_string());
        }
        Rc::new(disabled)
    };
    let pause_options = Rc::new(vec![
        DropDownOption::new("pause_global", html! { translate.t("LABEL.METADATA_QUEUE_PAUSE_GLOBAL") }, false),
        DropDownOption::new("pause_type", html! { translate.t("LABEL.METADATA_QUEUE_PAUSE_TYPE") }, false),
        DropDownOption::new("pause_input", html! { translate.t("LABEL.METADATA_QUEUE_PAUSE_INPUT") }, false),
        DropDownOption::new("resume_global", html! { translate.t("LABEL.METADATA_QUEUE_RESUME_GLOBAL") }, false),
        DropDownOption::new("resume_type", html! { translate.t("LABEL.METADATA_QUEUE_RESUME_TYPE") }, false),
        DropDownOption::new("resume_input", html! { translate.t("LABEL.METADATA_QUEUE_RESUME_INPUT") }, false),
    ]);
    let bulk_enabled = bulk_actions_enabled(&current_selection, &filter, *server_selected_count);
    let bulk_children = html! {
        <>
            <TextButton name="bulk_delete" icon="Delete" title={translate.t("LABEL.DELETE")} onclick={on_bulk_action.clone()} disabled={!bulk_enabled} />
            <TextButton name="bulk_ignore" title={translate.t("LABEL.METADATA_QUEUE_IGNORE")} onclick={on_bulk_action.clone()} disabled={!bulk_enabled} />
            <DropDownIconButton name="bulk_pause_menu" icon="Pause"
                aria_label={Some(translate.t("LABEL.METADATA_QUEUE_PAUSE_MENU"))}
                options={pause_options.clone()}
                disabled_ids={Some(pause_disabled_ids.clone())} on_select={on_bulk_pause.clone()} />
        </>
    };

    html! {
        <div class="tp__metadata-queue">
            <PageHeader title={title}>
                if actions_visible(can_write) {
                    <DropDownIconButton name="queue_pause_menu" icon="Pause"
                        aria_label={Some(translate.t("LABEL.METADATA_QUEUE_PAUSE_MENU"))}
                        options={pause_options.clone()}
                        disabled_ids={Some(pause_disabled_ids.clone())} on_select={on_bulk_pause.clone()} />
                }
            </PageHeader>
            { stats_header(&stats, &translate) }
            <div class="tp__metadata-queue__filters">
                <div class="tp__form-field tp__form-field__text">
                    <FieldLabel label={translate.t("LABEL.INPUT")} field_id="METADATA_QUEUE.INPUT" />
                    <Select name="metadata_queue_input_filter" aria_label={Some(translate.t("LABEL.INPUT"))} options={input_options} on_select={on_input_select.clone()} />
                </div>
                <div class="tp__form-field tp__form-field__text">
                    <FieldLabel label={translate.t("LABEL.METADATA_QUEUE_COL_TYPE")} field_id="METADATA_QUEUE.TYPE" />
                    <Select name="metadata_queue_type_filter" aria_label={Some(translate.t("LABEL.METADATA_QUEUE_COL_TYPE"))} options={type_options} on_select={on_type_select.clone()} />
                </div>
                <div class="tp__form-field tp__form-field__bool">
                    <ToggleSwitch value={filter.tmdb} aria_label={Some(translate.t("LABEL.METADATA_QUEUE_TMDB_ONLY"))}
                        on_change={on_tmdb_toggle.clone()} />
                    <FieldLabel label={translate.t("LABEL.METADATA_QUEUE_TMDB_ONLY")} field_id="METADATA_QUEUE.TMDB_ONLY" />
                </div>
                <RegexSelectField label={Some(translate.t("LABEL.REGEXP"))} pattern={(*regex_pattern).clone()}
                    target={(*regex_target).clone()} targets={regex_targets} on_change={on_regex_change.clone()} />
            </div>
            { if shows_refresh_error(*fetch_failed, true) {
                html! {
                    <div class="tp__metadata-queue__note" role="alert">
                        <span>{ translate.t("LABEL.METADATA_QUEUE_LOAD_FAILED") }</span>
                        { " " }
                        <TextButton name="metadata_queue_retry_refresh" icon="Refresh"
                            title={translate.t("LABEL.RETRY")} onclick={retry_now.clone()} />
                    </div>
                }
            } else {
                html! {}
            } }
            if actions_visible(can_write) && query_current && bulk_bar_visible(&current_selection, &filter) {
                <BulkActionBar
                    count_label={t_fmt(&translate, "LABEL.METADATA_QUEUE_SELECTED_COUNT", &[("count", &selected_count.to_string())])}
                    select_all_label={select_all_label.clone()}
                    on_select_all_matches={on_select_all_matches.clone()}
                    clear_label={translate.t("LABEL.DESELECT_ALL")}
                    on_clear={clear_selection.clone()}>
                    { bulk_children.clone() }
                </BulkActionBar>
            }
            <PagedTable<MetadataQueueEntryDto> definition={definition} page={clamped_page(*page, response.page.total_pages)}
                page_size={*page_size} total_items={response.page.total_items}
                total_pages={response.page.total_pages} has_prev={response.page.has_prev} has_next={response.page.has_next}
                on_page_change={on_page_change.clone()} on_page_size_change={on_page_size_change.clone()} />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yew::Reducible;

    #[test]
    fn select_column_renders_its_header_cell() {
        assert!(MetadataQueueColumn::Select.definition().content, "select column carries the page checkbox");
    }

    #[test]
    fn load_error_replaces_spinner_only_without_data() {
        assert!(shows_load_error(true, false));
        assert!(!shows_load_error(true, true));
        assert!(!shows_load_error(false, false));
    }

    #[test]
    fn refresh_error_banner_keeps_current_listing() {
        assert!(shows_refresh_error(true, true));
        assert!(!shows_refresh_error(true, false));
        assert!(!shows_refresh_error(false, true));
    }

    #[test]
    fn exclusions_drop_only_when_the_page_covers_the_whole_query() {
        let filter = MetadataQueueFilterDto::default();
        let mut selection = new_queue_selection();
        selection.select_all_matches(filter.clone());
        selection.toggle("mq1.in.vod.2.5".to_string());
        assert!(!selection.is_selected(&"mq1.in.vod.2.5".to_string()));

        // The entry left this page but the query holds more rows: the
        // exclusion stays, because the entry may sit on another page.
        let page_without_it = vec!["mq1.in.vod.3.1".to_string()];
        assert!(!prune_exclusions_for_page(&mut selection, &page_without_it, 10));
        assert!(!selection.is_selected(&"mq1.in.vod.2.5".to_string()), "off-page exclusion survives");

        // A page covering the whole query proves the entry is gone.
        let whole_query = vec!["mq1.in.vod.3.1".to_string()];
        assert!(prune_exclusions_for_page(&mut selection, &whole_query, 1));
        assert!(selection.is_selected(&"mq1.in.vod.2.5".to_string()), "the stale exclusion no longer excludes");
    }

    #[test]
    fn clearing_for_a_filter_change_advances_the_revision() {
        let mut selection = new_queue_selection();
        selection.toggle("mq1.in.vod.2.5".to_string());
        let submitted_revision = selection.revision();

        let mut cleared = cleared_queue_selection(&selection);
        assert_eq!(cleared.revision(), submitted_revision + 1, "clearing advances the revision");
        cleared.toggle("mq1.in.vod.3.1".to_string());
        assert!(!cleared.clear_if_revision(submitted_revision), "the stale action cannot clear the new selection");
        assert!(cleared.is_selected(&"mq1.in.vod.3.1".to_string()), "the newer selection survives");
    }

    #[test]
    fn reducer_prunes_exclusions_from_the_latest_selection() {
        let filter = MetadataQueueFilterDto::default();
        let state = Rc::new(QueueSelection::default());
        let state = state.reduce(QueueSelectionAction::SelectAllMatches(filter));
        let state = state.reduce(QueueSelectionAction::Toggle("mq1.in.vod.2.5".to_string()));
        assert!(!state.selection.is_selected(&"mq1.in.vod.2.5".to_string()));
        let submitted_revision = state.selection.revision();

        // The page covers the whole query, so the exclusion leaves with the queue.
        let state = state.reduce(QueueSelectionAction::PruneExclusions {
            page_ids: vec!["mq1.in.vod.3.1".to_string()],
            total_items: 1,
        });
        assert!(state.selection.is_selected(&"mq1.in.vod.3.1".to_string()));
        assert!(state.selection.is_selected(&"mq1.in.vod.2.9".to_string()), "the departed exclusion pruned");
        assert_eq!(state.selection.revision(), submitted_revision, "pruning leaves the revision untouched");

        // A partial page never prunes an off-page exclusion.
        let state = state.reduce(QueueSelectionAction::Toggle("mq1.in.vod.2.5".to_string()));
        let state = state.reduce(QueueSelectionAction::PruneExclusions {
            page_ids: vec!["mq1.in.vod.3.1".to_string()],
            total_items: 10,
        });
        assert!(!state.selection.is_selected(&"mq1.in.vod.2.9".to_string()), "off-page exclusion survives");
    }

    #[test]
    fn reducer_revision_check_reads_the_current_selection() {
        let state = Rc::new(QueueSelection::default());
        let state = state.reduce(QueueSelectionAction::Toggle("mq1.in.vod.2.5".to_string()));
        let submitted_revision = state.selection.revision();

        // A newer selection lands while the request runs.
        let state = state.reduce(QueueSelectionAction::Toggle("mq1.in.vod.3.1".to_string()));
        let state = state.reduce(QueueSelectionAction::ClearIfRevision(submitted_revision));
        assert!(state.selection.is_selected(&"mq1.in.vod.3.1".to_string()), "the newer selection survives");

        let current = state.selection.revision();
        let state = state.reduce(QueueSelectionAction::ClearIfRevision(current));
        assert!(!state.selection.is_selected(&"mq1.in.vod.3.1".to_string()), "an unchanged selection clears");
    }

    #[test]
    fn query_identity_must_match_the_shown_filter() {
        let shown = MetadataQueueFilterDto { input: Some("input_a".to_string()), ..MetadataQueueFilterDto::default() };
        let other = MetadataQueueFilterDto { input: Some("input_b".to_string()), ..MetadataQueueFilterDto::default() };
        assert!(!query_is_current(None, &shown));
        assert!(query_is_current(Some(&shown), &shown));
        assert!(!query_is_current(Some(&shown), &other));
    }
}
