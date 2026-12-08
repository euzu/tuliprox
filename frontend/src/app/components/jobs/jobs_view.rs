//! The Jobs page: a summary of what is running, waiting and failing, and the queue of every
//! lane the caller may read, busiest first. Lanes are in [`JOB_LANES`] order within a group.

use super::{
    job_format::{job_lane_icon, job_lane_title, lane_is_active, lanes_in_view, summarize_lanes},
    job_queue_panel::JobQueuePanel,
    use_job_refresh::{use_job_refresh, use_ticking_now_ms, ReloadOrder},
};
use crate::{
    app::components::{Breadcrumbs, TabItem, TabSet, TextButton},
    error::Error,
    hooks::use_service_context,
    html_if,
    i18n::use_translation,
    services::JobService,
};
use log::warn;
use shared::model::{job_lane_read_permission, JobLaneDto, JOB_LANES};
use std::rc::Rc;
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

#[component]
pub fn JobsView() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let readable = readable_lanes(|lane| services.auth.has_permission(job_lane_read_permission(lane)));
    let breadcrumbs = use_memo((), |()| Rc::new(vec![translate.t("LABEL.JOBS")]));

    let lanes = use_state(|| None::<Rc<Vec<JobLaneDto>>>);
    let load_failed = use_state(|| false);
    let selected_lane = use_state(|| None::<String>);
    let failed_only = use_state(|| false);
    let reload_order = use_mut_ref(ReloadOrder::default);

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
        // A lane that left the snapshot falls back to the "all" tab instead of an empty page.
        let shown_lane =
            selected_lane.as_deref().filter(|selected| all_lanes.iter().any(|lane| lane.lane == *selected));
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
            <Breadcrumbs items={&*breadcrumbs}/>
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
        job_lane_read_permission, Permission, JOB_LANES, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
        JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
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
            [JOB_LANE_LIBRARY_SCAN, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_PLUGIN_TASK]
        );

        let system_only = readable_lanes(|lane| job_lane_read_permission(lane) == Permission::SystemRead);
        assert_eq!(system_only, [JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_PLUGIN_TASK]);

        let playlist_only = readable_lanes(|lane| job_lane_read_permission(lane) == Permission::PlaylistRead);
        assert_eq!(playlist_only, [JOB_LANE_PLAYLIST_UPDATE]);
        assert_eq!(readable_lanes(|_| false), Vec::<&str>::new());
    }
}
