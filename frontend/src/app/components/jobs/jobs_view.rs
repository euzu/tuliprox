//! The Jobs page: a summary of what is running, waiting and failing, and the queue of every
//! lane the caller may read, busiest first. Lanes are in [`JOB_LANES`] order within a group.

use super::{
    job_format::{job_lane_icon, job_lane_title, job_source_label, lane_is_active, lanes_in_view, summarize_lanes},
    job_queue_panel::JobQueuePanel,
    job_selection::{
        bulk_cancel_message, job_match_text, matching_job_keys, selectable_job_keys, selectable_jobs,
        tally_cancel_outcomes, BulkCancelToast, CancelOutcome, JobKey, JobRegexFilter, JobRegexTarget,
    },
    use_job_refresh::{use_job_refresh, use_ticking_now_ms, ReloadOrder},
};
use crate::{
    app::components::{
        BulkActionBar, DropDownOption, PageHeader, RegexSelectField, RegexSelectValue, Selection, TabItem, TabSet,
        TextButton,
    },
    error::Error,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    model::DialogResult,
    services::{DialogService, JobService},
};
use log::warn;
use shared::model::{job_lane_read_permission, job_lane_write_permission, JobLaneDto, JOB_LANES};
use std::{collections::HashSet, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// The lanes whose queue a caller with the given read permissions sees, in display order.
fn readable_lanes(can_read: impl Fn(&str) -> bool) -> Vec<&'static str> {
    JOB_LANES.into_iter().filter(|lane| can_read(lane)).collect()
}

/// The tab id of the "all lanes" tab; lane tabs use the lane name.
const TAB_ALL: &str = "all";

/// One figure of the summary strip.
fn summary_tile(label: String, value: usize, modifier: Option<&'static str>) -> Html {
    html! {
        <div class={classes!("tp__jobs-summary__tile", modifier)}>
            <span class="tp__jobs-summary__value">{value}</span>
            <span class="tp__jobs-summary__label">{label}</span>
        </div>
    }
}

fn new_job_selection() -> Selection<JobKey, JobRegexFilter> { Selection::with_stable_key(|key: &JobKey| key.clone()) }

/// Selection held by a reducer, so async completions dispatch against the
/// current selection instead of the value captured at submit time.
#[derive(Clone)]
struct JobSelectionState {
    selection: Selection<JobKey, JobRegexFilter>,
}

impl Default for JobSelectionState {
    fn default() -> Self { Self { selection: new_job_selection() } }
}

enum JobSelectionAction {
    Toggle(JobKey),
    TogglePage { keys: Vec<JobKey>, want_selected: bool },
    SetIds(Vec<JobKey>),
    Prune { present: Vec<JobKey> },
    Clear,
    ClearIfRevision(u64),
}

impl Reducible for JobSelectionState {
    type Action = JobSelectionAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        match action {
            JobSelectionAction::Toggle(key) => {
                let mut next = self.selection.clone();
                next.toggle(key);
                Rc::new(Self { selection: next })
            }
            JobSelectionAction::TogglePage { keys, want_selected } => {
                if self.selection.page_all_selected(&keys) == want_selected {
                    return self;
                }
                let mut next = self.selection.clone();
                next.toggle_page(&keys);
                Rc::new(Self { selection: next })
            }
            JobSelectionAction::SetIds(ids) => {
                let mut next = self.selection.clone();
                next.clear();
                next.toggle_page(&ids);
                Rc::new(Self { selection: next })
            }
            JobSelectionAction::Prune { present } => {
                let mut next = self.selection.clone();
                if next.retain_ids(&present) {
                    Rc::new(Self { selection: next })
                } else {
                    self
                }
            }
            JobSelectionAction::Clear => {
                let mut next = self.selection.clone();
                next.clear();
                Rc::new(Self { selection: next })
            }
            JobSelectionAction::ClearIfRevision(revision) => {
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

#[derive(Properties, Clone, PartialEq)]
struct SelectionToolbarProps {
    pattern: String,
    target: String,
    targets: Rc<Vec<DropDownOption>>,
    on_regex_change: Callback<RegexSelectValue>,
    count_label: String,
    on_clear: Callback<()>,
    on_bulk_cancel: Callback<String>,
    bulk_busy: bool,
    show_bar: bool,
}

/// The regex select field and, while jobs are selected, the bulk cancel bar.
#[component]
fn SelectionToolbar(props: &SelectionToolbarProps) -> Html {
    let translate = use_translation();
    let bulk_button = html! {
        <TextButton name="bulk_cancel_jobs" icon="Cancel" title={translate.t("JOBS.QUEUE.CANCEL")}
            onclick={props.on_bulk_cancel.clone()} disabled={props.bulk_busy} />
    };
    html! {
        <>
            <RegexSelectField label={Some(translate.t("LABEL.REGEXP"))}
                placeholder={Some(translate.t("JOBS.SELECTION.REGEX_PLACEHOLDER"))}
                pattern={props.pattern.clone()} target={props.target.clone()} targets={props.targets.clone()}
                on_change={props.on_regex_change.clone()} />
            { html_if!(props.show_bar, {
                <BulkActionBar count_label={props.count_label.clone()}
                    clear_label={translate.t("LABEL.DESELECT_ALL")} on_clear={props.on_clear.clone()}>
                    { bulk_button.clone() }
                </BulkActionBar>
            }) }
        </>
    }
}

#[component]
pub fn JobsView() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let readable = readable_lanes(|lane| services.auth.has_permission(job_lane_read_permission(lane)));

    let lanes = use_state(|| None::<Rc<Vec<JobLaneDto>>>);
    let load_failed = use_state(|| false);
    let selected_lane = use_state(|| None::<String>);
    let failed_only = use_state(|| false);
    let reload_order = use_mut_ref(ReloadOrder::default);
    let dialog = use_context::<DialogService>();
    let selection = use_reducer(JobSelectionState::default);
    let selection_dispatcher = selection.dispatcher();
    let regex_pattern = use_state(String::new);
    let regex_target = use_state(|| "title".to_string());
    let bulk_busy = use_state(|| false);

    let reload = {
        let lanes = lanes.clone();
        let load_failed = load_failed.clone();
        Callback::from(move |()| {
            let lanes = lanes.clone();
            let load_failed = load_failed.clone();
            let reload_order = reload_order.clone();
            let generation = reload_order.borrow_mut().issue();
            spawn_local(async move {
                let response = JobService::fetch_snapshot().await;
                // Event bursts start reloads faster than a slow fetch answers; show every
                // answer that is newer than the one on screen, not only the latest request's.
                if !reload_order.borrow_mut().accept(generation) {
                    return;
                }
                match response {
                    Ok(snapshot) => {
                        load_failed.set(false);
                        lanes.set(Some(Rc::new(snapshot.lanes)));
                    }
                    // A server without the job queue has no lanes to show.
                    Err(Error::NotFound) => {
                        load_failed.set(false);
                        lanes.set(Some(Rc::default()));
                    }
                    Err(err) => {
                        warn!("Failed to load the job queue: {err}");
                        load_failed.set(true);
                    }
                }
            });
        })
    };
    use_job_refresh(None, !readable.is_empty(), reload.clone());

    let all_lanes: Vec<JobLaneDto> = lanes
        .as_ref()
        .map(|lanes| lanes.iter().filter(|lane| readable.contains(&lane.lane.as_str())).cloned().collect())
        .unwrap_or_default();
    let has_live_jobs = all_lanes.iter().any(lane_is_active);
    let now = use_ticking_now_ms(has_live_jobs);

    // A lane that left the snapshot falls back to the "all" tab instead of an empty page.
    let shown_lane = selected_lane.as_deref().filter(|selected| all_lanes.iter().any(|lane| lane.lane == *selected));
    let shown_selectable = selectable_job_keys(
        &all_lanes,
        |lane| services.auth.has_permission(job_lane_write_permission(lane)),
        shown_lane,
        *failed_only,
    );

    // A refresh drops the selection of jobs that left the queue or the shown lanes.
    {
        let selection_dispatcher = selection_dispatcher.clone();
        use_effect_with(shown_selectable.clone(), move |present| {
            selection_dispatcher.dispatch(JobSelectionAction::Prune { present: present.clone() });
            || ()
        });
    }

    let current_selection = selection.selection.clone();
    let current_filter =
        JobRegexFilter { pattern: (*regex_pattern).clone(), target: JobRegexTarget::from_id(&regex_target) };
    let selected_jobs: Rc<HashSet<JobKey>> = Rc::new(current_selection.selected_ids().into_iter().collect());
    let selected_count = selected_jobs.len();
    let regex_targets = Rc::new(vec![
        DropDownOption::new(
            JobRegexTarget::Title.id(),
            html! { translate.t(JobRegexTarget::Title.label_key()) },
            *regex_target == JobRegexTarget::Title.id(),
        ),
        DropDownOption::new(
            JobRegexTarget::Source.id(),
            html! { translate.t(JobRegexTarget::Source.label_key()) },
            *regex_target == JobRegexTarget::Source.id(),
        ),
        DropDownOption::new(
            JobRegexTarget::Lane.id(),
            html! { translate.t(JobRegexTarget::Lane.label_key()) },
            *regex_target == JobRegexTarget::Lane.id(),
        ),
    ]);

    let on_toggle_job = {
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |key: JobKey| selection_dispatcher.dispatch(JobSelectionAction::Toggle(key)))
    };
    let on_toggle_jobs = {
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |(keys, want_selected): (Vec<JobKey>, bool)| {
            selection_dispatcher.dispatch(JobSelectionAction::TogglePage { keys, want_selected });
        })
    };
    let clear_job_selection = {
        let selection_dispatcher = selection_dispatcher.clone();
        Callback::from(move |()| selection_dispatcher.dispatch(JobSelectionAction::Clear))
    };

    let on_regex_change = {
        let regex_pattern = regex_pattern.clone();
        let regex_target = regex_target.clone();
        let selection_dispatcher = selection_dispatcher.clone();
        let services = services.clone();
        let translate = translate.clone();
        let all_lanes = all_lanes.clone();
        let only_lane = shown_lane.map(str::to_string);
        let failed_only = *failed_only;
        Callback::from(move |value: RegexSelectValue| {
            regex_pattern.set(value.pattern.clone());
            regex_target.set(value.target.clone());
            // An invalid pattern shows its error in the field and keeps the selection.
            if crate::app::components::regex_validation_error(&value.pattern).is_some() {
                return;
            }
            if value.pattern.is_empty() {
                selection_dispatcher.dispatch(JobSelectionAction::SetIds(Vec::new()));
                return;
            }
            let Ok(regex) = regex::Regex::new(&value.pattern) else { return };
            let target = JobRegexTarget::from_id(&value.target);
            let texts: Vec<_> = selectable_jobs(
                &all_lanes,
                |lane| services.auth.has_permission(job_lane_write_permission(lane)),
                only_lane.as_deref(),
                failed_only,
            )
            .into_iter()
            .map(|job| {
                job_match_text(
                    job,
                    &job_lane_title(|key| translate.t(key), &job.lane),
                    &job_source_label(|key| translate.t(key), &job.source),
                )
            })
            .collect();
            selection_dispatcher.dispatch(JobSelectionAction::SetIds(matching_job_keys(&texts, target, &regex)));
        })
    };

    // One confirmation, then the single cancel request per job, one after another.
    let on_bulk_cancel = {
        let services = services.clone();
        let translate = translate.clone();
        let dialog = dialog.clone();
        let bulk_busy = bulk_busy.clone();
        let selection_dispatcher = selection_dispatcher.clone();
        let submitted_selection = current_selection.clone();
        let reload = reload.clone();
        Callback::from(move |_: String| {
            if *bulk_busy {
                return;
            }
            let mut keys = submitted_selection.selected_ids();
            keys.sort();
            keys.dedup();
            if keys.is_empty() {
                return;
            }
            let submitted_revision = submitted_selection.revision();
            let services = services.clone();
            let translate = translate.clone();
            let dialog = dialog.clone();
            let bulk_busy = bulk_busy.clone();
            let selection_dispatcher = selection_dispatcher.clone();
            let reload = reload.clone();
            spawn_local(async move {
                let Some(dialog) = dialog else { return };
                let question = translate.t("JOBS.SELECTION.CANCEL_CONFIRM").replace("{count}", &keys.len().to_string());
                if dialog.confirm(&question).await != DialogResult::Ok {
                    return;
                }
                bulk_busy.set(true);
                let mut outcomes = Vec::with_capacity(keys.len());
                for (lane, id) in &keys {
                    outcomes.push(match JobService::cancel(lane, id).await {
                        Ok(_) => CancelOutcome::Cancelled,
                        Err(Error::NotFound | Error::Conflict(_)) => CancelOutcome::Gone,
                        Err(_) => CancelOutcome::Failed,
                    });
                }
                bulk_busy.set(false);
                let (cancelled, failed) = tally_cancel_outcomes(&outcomes);
                let (key, toast) = bulk_cancel_message(cancelled, keys.len());
                let text = translate
                    .t(key)
                    .replace("{cancelled}", &cancelled.to_string())
                    .replace("{failed}", &failed.to_string())
                    .replace("{total}", &keys.len().to_string());
                match toast {
                    BulkCancelToast::Success => services.toastr.success(text),
                    BulkCancelToast::Partial => services.toastr.warning(text),
                    BulkCancelToast::Failed => services.toastr.error(text),
                }
                selection_dispatcher.dispatch(JobSelectionAction::ClearIfRevision(submitted_revision));
                reload.emit(());
            });
        })
    };

    let body = if readable.is_empty() {
        html! { <p class="tp__job-queue__empty">{ translate.t("JOBS.VIEW.NO_LANES") }</p> }
    } else if lanes.is_none() {
        if *load_failed {
            Html::default()
        } else {
            html! { <p class="tp__job-queue__empty">{ translate.t("LABEL.LOADING") }</p> }
        }
    } else {
        let summary = summarize_lanes(&all_lanes, now);
        let active_tab = shown_lane.unwrap_or(TAB_ALL).to_string();
        // Only the tab in view holds queue panels; the hidden ones stay empty so each panel
        // is mounted once.
        let lane_list = || {
            let in_view = lanes_in_view(&all_lanes, shown_lane, *failed_only);
            html! {
                <div class="tp__jobs-view__lanes">
                    { html_if!(in_view.is_empty(), {
                        <p class="tp__job-queue__empty">{ translate.t("JOBS.VIEW.NO_MATCH") }</p>
                    }) }
                    { for in_view.into_iter().map(|lane| html! {
                        <JobQueuePanel
                            key={lane.lane.clone()}
                            lane={Rc::new(lane.clone())}
                            now={now}
                            on_changed={reload.clone()}
                            failed_only={*failed_only}
                            selected_jobs={Rc::clone(&selected_jobs)}
                            on_toggle_job={on_toggle_job.clone()}
                            on_toggle_jobs={on_toggle_jobs.clone()}
                            bulk_busy={*bulk_busy}
                        />
                    }) }
                </div>
            }
        };
        let tab = |id: &str, title: String, icon: &str, badge: Option<String>| TabItem {
            id: id.to_string(),
            title,
            icon: icon.to_string(),
            children: if id == active_tab { lane_list() } else { Html::default() },
            active_class: None,
            inactive_class: None,
            badge,
        };
        let mut tabs = vec![tab(TAB_ALL, translate.t("JOBS.VIEW.FILTER_ALL"), "Hourglass", None)];
        tabs.extend(all_lanes.iter().map(|lane| {
            let busy = lane.running.len() + lane.queued.len();
            tab(
                &lane.lane,
                job_lane_title(|key| translate.t(key), &lane.lane),
                job_lane_icon(&lane.lane),
                (busy > 0).then(|| busy.to_string()),
            )
        }));
        let on_tab_change = {
            let selected_lane = selected_lane.clone();
            Callback::from(move |id: String| selected_lane.set((id != TAB_ALL).then_some(id)))
        };
        let failed_toggle = {
            let failed_only = failed_only.clone();
            Callback::from(move |_: String| failed_only.set(!*failed_only))
        };
        html! {
            <>
                <div class="tp__jobs-summary">
                    <div class="tp__jobs-summary__tiles" role="status">
                        { summary_tile(translate.t("JOBS.VIEW.SUMMARY_RUNNING"), summary.running, None) }
                        { summary_tile(translate.t("JOBS.VIEW.SUMMARY_WAITING"), summary.waiting, None) }
                        { summary_tile(
                            translate.t("JOBS.VIEW.SUMMARY_FAILED"),
                            summary.failed_24h,
                            (summary.failed_24h > 0).then_some("tp__jobs-summary__tile--failed"),
                        ) }
                    </div>
                    <TextButton
                        name="failed_only"
                        icon="Warning"
                        title={translate.t("JOBS.VIEW.FAILED_ONLY")}
                        class={if *failed_only { "active" } else { "" }}
                        aria_pressed={Some((*failed_only).to_string())}
                        onclick={failed_toggle}
                    />
                </div>
                { html_if!(!shown_selectable.is_empty(), {
                    <SelectionToolbar
                        pattern={(*regex_pattern).clone()}
                        target={(*regex_target).clone()}
                        targets={regex_targets.clone()}
                        on_regex_change={on_regex_change.clone()}
                        count_label={translate.t("JOBS.SELECTION.SELECTED_COUNT").replace("{count}", &selected_count.to_string())}
                        on_clear={clear_job_selection.clone()}
                        on_bulk_cancel={on_bulk_cancel.clone()}
                        bulk_busy={*bulk_busy}
                        show_bar={!current_selection.is_empty_target(&current_filter)}
                    />
                }) }
                <TabSet
                    tabs={Rc::new(tabs)}
                    class="tp__jobs-view__tabset"
                    active_tab={Some(active_tab.clone())}
                    on_tab_change={on_tab_change}
                />
            </>
        }
    };

    html! {
        <div class="tp__jobs-view">
            <PageHeader title={translate.t("LABEL.JOBS")} />
            { html_if!(*load_failed, {
                <div class="tp__job-queue__load-error" role="alert">
                    <span class="tp__error-text">{translate.t("JOBS.QUEUE.LOAD_FAILED")}</span>
                    <TextButton name="retry_jobs" icon="Refresh" title={translate.t("LABEL.RETRY")}
                        onclick={reload.reform(|_: String| ())} />
                </div>
            }) }
            <div class="tp__jobs-view__body">{ body }</div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::readable_lanes;
    use shared::model::{
        job_lane_read_permission, Permission, JOB_LANES, JOB_LANE_ALIAS_ACCOUNT_CHECK, JOB_LANE_GEOIP_UPDATE,
        JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
    };

    #[test]
    fn every_lane_shows_in_lane_order_for_a_caller_who_reads_everything() {
        assert_eq!(readable_lanes(|_| true), JOB_LANES);
    }

    #[test]
    fn each_lane_follows_its_own_read_permission() {
        let granted = [Permission::LibraryRead, Permission::SystemRead];
        let lanes = readable_lanes(|lane| granted.contains(&job_lane_read_permission(lane)));
        assert_eq!(
            lanes,
            [
                JOB_LANE_LIBRARY_SCAN,
                JOB_LANE_GEOIP_UPDATE,
                JOB_LANE_IMDB_RATINGS_UPDATE,
                JOB_LANE_PLUGIN_TASK,
                JOB_LANE_ALIAS_ACCOUNT_CHECK
            ]
        );

        let system_only = readable_lanes(|lane| job_lane_read_permission(lane) == Permission::SystemRead);
        assert_eq!(
            system_only,
            [JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_PLUGIN_TASK, JOB_LANE_ALIAS_ACCOUNT_CHECK]
        );

        let playlist_only = readable_lanes(|lane| job_lane_read_permission(lane) == Permission::PlaylistRead);
        assert_eq!(playlist_only, [JOB_LANE_PLAYLIST_UPDATE]);
        assert_eq!(readable_lanes(|_| false), Vec::<&str>::new());
    }
}

#[cfg(test)]
mod selection_tests {
    use super::{JobSelectionAction, JobSelectionState};
    use std::rc::Rc;
    use yew::Reducible;

    fn key(lane: &str, id: &str) -> (String, String) { (lane.to_string(), id.to_string()) }

    fn state_with(keys: Vec<(String, String)>) -> Rc<JobSelectionState> {
        Rc::new(JobSelectionState::default()).reduce(JobSelectionAction::SetIds(keys))
    }

    fn selected(state: &JobSelectionState) -> Vec<(String, String)> {
        let mut ids = state.selection.selected_ids();
        ids.sort();
        ids
    }

    #[test]
    fn set_ids_replaces_the_selection() {
        let state = state_with(vec![key("a", "1")]);
        let state = state.reduce(JobSelectionAction::SetIds(vec![key("b", "2"), key("a", "3")]));
        assert_eq!(selected(&state), vec![key("a", "3"), key("b", "2")]);
        let state = state.reduce(JobSelectionAction::SetIds(Vec::new()));
        assert_eq!(selected(&state), Vec::<(String, String)>::new());
    }

    #[test]
    fn prune_drops_jobs_that_left_the_queue() {
        let state = state_with(vec![key("a", "1"), key("a", "2"), key("b", "1")]);
        let present = vec![key("a", "2"), key("b", "1"), key("b", "9")];
        let state = state.reduce(JobSelectionAction::Prune { present });
        assert_eq!(selected(&state), vec![key("a", "2"), key("b", "1")]);
    }

    #[test]
    fn prune_keeps_the_revision_so_a_completed_action_still_clears() {
        let state = state_with(vec![key("a", "1"), key("a", "2")]);
        let submitted = state.selection.revision();
        let state = state.reduce(JobSelectionAction::Prune { present: vec![key("a", "2")] });
        assert_eq!(selected(&state), vec![key("a", "2")]);
        let state = state.reduce(JobSelectionAction::ClearIfRevision(submitted));
        assert_eq!(selected(&state), Vec::<(String, String)>::new());
    }

    #[test]
    fn toggle_page_selects_and_deselects_the_shown_keys() {
        let page = vec![key("a", "1"), key("a", "2")];
        let state = state_with(vec![key("b", "1")]);
        let state = state.reduce(JobSelectionAction::TogglePage { keys: page.clone(), want_selected: true });
        assert_eq!(selected(&state), vec![key("a", "1"), key("a", "2"), key("b", "1")]);
        // A repeated want for the already reached state changes nothing.
        let same = state.clone().reduce(JobSelectionAction::TogglePage { keys: page.clone(), want_selected: true });
        assert_eq!(selected(&same), selected(&state));
        let state = state.reduce(JobSelectionAction::TogglePage { keys: page, want_selected: false });
        assert_eq!(selected(&state), vec![key("b", "1")]);
    }

    #[test]
    fn a_job_in_another_lane_is_a_different_selection() {
        let state = state_with(vec![key("a", "1")]);
        let state = state.reduce(JobSelectionAction::Toggle(key("b", "1")));
        assert!(state.selection.is_selected(&key("a", "1")));
        assert!(state.selection.is_selected(&key("b", "1")));
    }
}
