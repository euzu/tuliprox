//! The Jobs page: the queue of every lane the caller may read, in [`JOB_LANES`] order.

use super::JobQueuePanel;
use crate::{app::components::Breadcrumbs, hooks::use_service_context, i18n::use_translation};
use std::rc::Rc;
use shared::model::{job_lane_read_permission, JOB_LANES};
use yew::prelude::*;

/// The lanes whose queue a caller with the given read permissions sees, in display order.
fn readable_lanes(can_read: impl Fn(&str) -> bool) -> Vec<&'static str> {
    JOB_LANES.into_iter().filter(|lane| can_read(lane)).collect()
}

#[component]
pub fn JobsView() -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let lanes = readable_lanes(|lane| services.auth.has_permission(job_lane_read_permission(lane)));

    let breadcrumbs = use_memo((), |()| Rc::new(vec![translate.t("LABEL.JOBS")]));

    html! {
        <div class="tp__jobs-view">
            <Breadcrumbs items={&*breadcrumbs}/>
            <div class="tp__jobs-view__body">
                if lanes.is_empty() {
                    <p class="tp__job-queue__empty">{ translate.t("JOBS.VIEW.NO_LANES") }</p>
                } else {
                    { for lanes.into_iter().map(|lane| html! { <JobQueuePanel key={lane} lane={lane} /> }) }
                }
            </div>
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
