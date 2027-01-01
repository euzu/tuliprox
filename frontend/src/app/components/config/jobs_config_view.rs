//! Config > Jobs: one card per job lane, all editing the `jobs:` block of `config.yml`.

use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                use_emit_mapped,
            },
            job_lane_is_serial, job_lane_title,
            number_input::NumberInput,
            AppIcon, Card,
        },
        context::ConfigContext,
    },
    config_field, config_field_bool, config_field_child, edit_field_bool, generate_form_reducer, html_if,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::{
    JobLaneConfigDto, JobsConfigDto, JOB_LANE_ALIAS_ACCOUNT_CHECK, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
};
use yew::prelude::*;

const LABEL_QUEUE_SIZE: &str = "JOBS.CONFIG.QUEUE_SIZE";
const LABEL_HISTORY_SIZE: &str = "JOBS.CONFIG.HISTORY_SIZE";
const LABEL_MAX_PARALLEL: &str = "JOBS.CONFIG.MAX_PARALLEL";
const LABEL_PENDING_TTL_SECS: &str = "JOBS.CONFIG.PENDING_TTL_SECS";
const LABEL_PER_SOURCE_LIMIT: &str = "JOBS.CONFIG.PER_SOURCE_LIMIT";
const LABEL_PER_PLUGIN_LIMIT: &str = "JOBS.CONFIG.PER_PLUGIN_LIMIT";
const LABEL_PERSIST_PENDING: &str = "JOBS.CONFIG.PERSIST_PENDING";
const LABEL_PERSIST_HISTORY: &str = "JOBS.CONFIG.PERSIST_HISTORY";
const LABEL_MAX_RUN_SECS: &str = "JOBS.CONFIG.MAX_RUN_SECS";
const LABEL_RETRY_ATTEMPTS: &str = "JOBS.CONFIG.RETRY_ATTEMPTS";
const LABEL_RETRY_BACKOFF_SECS: &str = "JOBS.CONFIG.RETRY_BACKOFF_SECS";
const LABEL_WAIT_ALERT_SECS: &str = "JOBS.CONFIG.WAIT_ALERT_SECS";
const LABEL_OFF: &str = "JOBS.CONFIG.OFF";
const LABEL_NEVER: &str = "JOBS.CONFIG.NEVER";
const LABEL_NO_LIMIT: &str = "JOBS.CONFIG.NO_LIMIT";
const INFO_MAX_PARALLEL: &str = "JOBS.CONFIG.MAX_PARALLEL_INFO";
const INFO_SERIAL_LANE: &str = "JOBS.CONFIG.SERIAL_LANE_INFO";
const INFO_PLUGIN_TASK_LANE: &str = "JOBS.CONFIG.PLUGIN_TASK_LANE_INFO";
const INFO_ZERO_VALUES: &str = "JOBS.CONFIG.ZERO_VALUES_INFO";
const INFO_PARALLEL_MODE_OFF: &str = "JOBS.CONFIG.PARALLEL_MODE_OFF_INFO";

generate_form_reducer!(
    state: JobLaneConfigFormState { form: JobLaneConfigDto },
    action_name: JobLaneConfigFormAction,
    fields {
        QueueSize => queue_size: u16,
        HistorySize => history_size: u16,
        MaxParallel => max_parallel: u8,
        PendingTtlSecs => pending_ttl_secs: u32,
        PerSourceLimit => per_source_limit: u16,
        PerPluginLimit => per_plugin_limit: u16,
        PersistPending => persist_pending: bool,
        PersistHistory => persist_history: bool,
        MaxRunSecs => max_run_secs: u32,
        RetryAttempts => retry_attempts: u8,
        RetryBackoffSecs => retry_backoff_secs: u32,
        WaitAlertSecs => wait_alert_secs: u32,
    }
);

/// The text of a setting where `0` switches the limit off.
fn zero_means(value: u64, zero_label: String) -> String {
    if value == 0 {
        zero_label
    } else {
        value.to_string()
    }
}

/// The help line under Max parallel jobs: what parallel runs mean for this lane.
fn max_parallel_info_key(lane: &str) -> &'static str { lane_rule_info_key(lane).unwrap_or(INFO_MAX_PARALLEL) }

/// The help line of a lane whose parallel runs follow a rule of their own, shown in read mode
/// too: a maintenance lane runs one job at a time, the plugin task lane never runs one task
/// twice at once.
fn lane_rule_info_key(lane: &str) -> Option<&'static str> {
    if job_lane_is_serial(lane) {
        Some(INFO_SERIAL_LANE)
    } else if lane == JOB_LANE_PLUGIN_TASK {
        Some(INFO_PLUGIN_TASK_LANE)
    } else {
        None
    }
}

/// The id of a lane's field, unique on the page so every label points at its own input.
///
/// The help button resolves the explanation from the id's suffix, so every lane shares
/// `EXPLANATION.JOB_LANE_CONFIG.*`.
fn lane_field_id(lane: &str, field: &str) -> String {
    format!("{}.JOB_LANE_CONFIG.{}", lane.to_ascii_uppercase(), field.to_ascii_uppercase())
}

/// Converts an accepted unsigned input into the lane field's integer type, saturating
/// oversized values so validation names the limit and mapping an empty field to `0`.
fn lane_number_from_input<T>(value: Option<u64>) -> T
where
    T: TryFrom<u64> + Bounded,
{
    value.map_or_else(|| T::try_from(0).unwrap_or(T::MAX_VALUE), |value| T::try_from(value).unwrap_or(T::MAX_VALUE))
}

/// A number setting of one lane; malformed numbers are rejected and rolled back by
/// `NumberInput`'s unsigned parser before reaching this callback, while empty fields reset
/// to `0` and oversized integers saturate so the lane's validation names the limit.
fn lane_number_field<T>(lane: &'static str, label: String, field: &'static str, value: T, dispatch: Callback<T>) -> Html
where
    T: Copy + Into<u64> + TryFrom<u64> + Bounded + 'static,
{
    let value: u64 = value.into();
    html! {
        <div class="tp__form-field tp__form-field__number">
            <NumberInput
                label={label}
                name={format!("{lane}_{field}")}
                field_id={Some(lane_field_id(lane, field))}
                u64_value={Some(value)}
                allow_empty_u64={true}
                on_change_u64={Some(Callback::from(move |value: Option<u64>| {
                    dispatch.emit(lane_number_from_input::<T>(value));
                }))}
            />
        </div>
    }
}

/// Sends a changed number of one field to the lane's form.
fn dispatch_field<T: 'static>(
    state: &UseReducerHandle<JobLaneConfigFormState>,
    action: fn(T) -> JobLaneConfigFormAction,
) -> Callback<T> {
    let state = state.clone();
    Callback::from(move |value| state.dispatch(action(value)))
}

/// The largest value of a field type, for saturating an oversized input.
trait Bounded {
    const MAX_VALUE: Self;
}

impl Bounded for u8 {
    const MAX_VALUE: Self = u8::MAX;
}

impl Bounded for u16 {
    const MAX_VALUE: Self = u16::MAX;
}

impl Bounded for u32 {
    const MAX_VALUE: Self = u32::MAX;
}

#[derive(Properties, Clone, PartialEq)]
struct JobLaneConfigCardProps {
    lane: &'static str,
    state: UseReducerHandle<JobLaneConfigFormState>,
    edit_mode: bool,
    /// The main config's `process_parallel`: without it playlist updates run one at a time.
    parallel_mode: bool,
}

/// Whether the lane's `max_parallel` has no effect because parallel mode (`process_parallel`) is off.
fn parallel_mode_blocks(lane: &str, parallel_mode: bool) -> bool { lane == JOB_LANE_PLAYLIST_UPDATE && !parallel_mode }

#[component]
fn JobLaneConfigCard(props: &JobLaneConfigCardProps) -> Html {
    let translate = use_translation();
    let lane = props.lane;
    let lane_state = props.state.clone();
    let title = job_lane_title(|key| translate.t(key), lane);

    let render_hint = |key: &str| {
        html! {
            <div class="tp__jobs-config-view__hint">
                <AppIcon name="Help"/>
                <span>{translate.t(key)}</span>
            </div>
        }
    };

    let parallel_mode_hint = if parallel_mode_blocks(lane, props.parallel_mode) {
        render_hint(INFO_PARALLEL_MODE_OFF)
    } else {
        Html::default()
    };

    if !props.edit_mode {
        return html! {
            <Card class="tp__config-view__card">
                <h1>{title}</h1>
                { config_field!(lane_state.form, translate.t(LABEL_QUEUE_SIZE), queue_size) }
                { config_field!(lane_state.form, translate.t(LABEL_HISTORY_SIZE), history_size) }
                { config_field!(lane_state.form, translate.t(LABEL_MAX_PARALLEL), max_parallel) }
                { parallel_mode_hint.clone() }
                { lane_rule_info_key(lane).map_or_else(Html::default, render_hint) }
                { config_field_child!(translate.t(LABEL_PENDING_TTL_SECS), "JOB_LANE_CONFIG.PENDING_TTL_SECS", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.pending_ttl_secs), translate.t(LABEL_NEVER))}
                    </span> }
                }) }
                { config_field_child!(translate.t(LABEL_PER_SOURCE_LIMIT), "JOB_LANE_CONFIG.PER_SOURCE_LIMIT", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.per_source_limit), translate.t(LABEL_NO_LIMIT))}
                    </span> }
                }) }
                { config_field_child!(translate.t(LABEL_PER_PLUGIN_LIMIT), "JOB_LANE_CONFIG.PER_PLUGIN_LIMIT", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.per_plugin_limit), translate.t(LABEL_NO_LIMIT))}
                    </span> }
                }) }
                { config_field_bool!(lane_state.form, translate.t(LABEL_PERSIST_PENDING), persist_pending) }
                { config_field_bool!(lane_state.form, translate.t(LABEL_PERSIST_HISTORY), persist_history) }
                { config_field_child!(translate.t(LABEL_MAX_RUN_SECS), "JOB_LANE_CONFIG.MAX_RUN_SECS", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.max_run_secs), translate.t(LABEL_NEVER))}
                    </span> }
                }) }
                { config_field_child!(translate.t(LABEL_RETRY_ATTEMPTS), "JOB_LANE_CONFIG.RETRY_ATTEMPTS", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.retry_attempts), translate.t(LABEL_OFF))}
                    </span> }
                }) }
                { html_if!(lane_state.form.retry_attempts > 0, {
                    config_field!(lane_state.form, translate.t(LABEL_RETRY_BACKOFF_SECS), retry_backoff_secs)
                }) }
                { config_field_child!(translate.t(LABEL_WAIT_ALERT_SECS), "JOB_LANE_CONFIG.WAIT_ALERT_SECS", {
                    html! { <span class="tp__form-field__value">
                        {zero_means(u64::from(lane_state.form.wait_alert_secs), translate.t(LABEL_NEVER))}
                    </span> }
                }) }
            </Card>
        };
    }

    let dispatch = |action: fn(u16) -> JobLaneConfigFormAction| dispatch_field(&lane_state, action);
    let dispatch_max_parallel = dispatch_field(&lane_state, JobLaneConfigFormAction::MaxParallel);
    let dispatch_pending_ttl = dispatch_field(&lane_state, JobLaneConfigFormAction::PendingTtlSecs);
    let form = &lane_state.form;
    let validation_error = form.validate(lane).err();

    html! {
        <Card class="tp__config-view__card">
            <h1>{title}</h1>
            { lane_number_field(lane, translate.t(LABEL_QUEUE_SIZE), "queue_size", form.queue_size,
                dispatch(JobLaneConfigFormAction::QueueSize)) }
            { lane_number_field(lane, translate.t(LABEL_HISTORY_SIZE), "history_size", form.history_size,
                dispatch(JobLaneConfigFormAction::HistorySize)) }
            { lane_number_field(lane, translate.t(LABEL_MAX_PARALLEL), "max_parallel", form.max_parallel,
                dispatch_max_parallel) }
            { render_hint(max_parallel_info_key(lane)) }
            { parallel_mode_hint }
            { lane_number_field(lane, translate.t(LABEL_PENDING_TTL_SECS), "pending_ttl_secs", form.pending_ttl_secs,
                dispatch_pending_ttl) }
            { lane_number_field(lane, translate.t(LABEL_PER_SOURCE_LIMIT), "per_source_limit", form.per_source_limit,
                dispatch(JobLaneConfigFormAction::PerSourceLimit)) }
            { lane_number_field(lane, translate.t(LABEL_PER_PLUGIN_LIMIT), "per_plugin_limit", form.per_plugin_limit,
                dispatch(JobLaneConfigFormAction::PerPluginLimit)) }
            { render_hint(INFO_ZERO_VALUES) }
            { edit_field_bool!(lane_state, translate.t(LABEL_PERSIST_PENDING), persist_pending, JobLaneConfigFormAction::PersistPending) }
            { edit_field_bool!(lane_state, translate.t(LABEL_PERSIST_HISTORY), persist_history, JobLaneConfigFormAction::PersistHistory) }
            { lane_number_field(lane, translate.t(LABEL_MAX_RUN_SECS), "max_run_secs", form.max_run_secs,
                dispatch_field(&lane_state, JobLaneConfigFormAction::MaxRunSecs)) }
            { lane_number_field(lane, translate.t(LABEL_RETRY_ATTEMPTS), "retry_attempts", form.retry_attempts,
                dispatch_field(&lane_state, JobLaneConfigFormAction::RetryAttempts)) }
            { lane_number_field(lane, translate.t(LABEL_RETRY_BACKOFF_SECS), "retry_backoff_secs", form.retry_backoff_secs,
                dispatch_field(&lane_state, JobLaneConfigFormAction::RetryBackoffSecs)) }
            { lane_number_field(lane, translate.t(LABEL_WAIT_ALERT_SECS), "wait_alert_secs", form.wait_alert_secs,
                dispatch_field(&lane_state, JobLaneConfigFormAction::WaitAlertSecs)) }
            {
                if let Some(error) = validation_error.as_ref() {
                    html! { <div class="tp__error-text" role="alert">{error.clone()}</div> }
                } else {
                    html! {}
                }
            }
        </Card>
    }
}

/// The lane forms, in `JobsConfigDto::lanes()` order, as the `jobs:` block they edit.
fn jobs_config(lanes: [&JobLaneConfigDto; 6]) -> JobsConfigDto {
    let [playlist_update, library_scan, geoip_update, imdb_ratings_update, plugin_task, alias_account_check] =
        lanes.map(JobLaneConfigDto::clone);
    JobsConfigDto { playlist_update, library_scan, geoip_update, imdb_ratings_update, plugin_task, alias_account_check }
}

#[component]
pub fn JobsConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");

    // One reducer per lane, in `JobsConfigDto::lanes()` order. The count is fixed, so the
    // hooks always run in the same order. Each starts on its own lane's defaults: the plugin
    // task lane runs more jobs at once than the others.
    let playlist_update = use_default_form_reducer!(JobLaneConfigFormState {
        form: JobLaneConfigDto::default_for(JOB_LANE_PLAYLIST_UPDATE)
    });
    let library_scan = use_default_form_reducer!(JobLaneConfigFormState {
        form: JobLaneConfigDto::default_for(JOB_LANE_LIBRARY_SCAN)
    });
    let geoip_update = use_default_form_reducer!(JobLaneConfigFormState {
        form: JobLaneConfigDto::default_for(JOB_LANE_GEOIP_UPDATE)
    });
    let imdb_ratings_update = use_default_form_reducer!(JobLaneConfigFormState {
        form: JobLaneConfigDto::default_for(JOB_LANE_IMDB_RATINGS_UPDATE)
    });
    let plugin_task =
        use_default_form_reducer!(JobLaneConfigFormState { form: JobLaneConfigDto::default_for(JOB_LANE_PLUGIN_TASK) });
    let alias_account_check = use_default_form_reducer!(JobLaneConfigFormState {
        form: JobLaneConfigDto::default_for(JOB_LANE_ALIAS_ACCOUNT_CHECK)
    });
    // Parallel playlist updates need parallel mode; the card says so while it is off.
    let parallel_mode = config_ctx.config.as_ref().is_some_and(|cfg| cfg.config.process_parallel);
    let lanes: [(&'static str, &UseReducerHandle<JobLaneConfigFormState>); 6] = [
        (JOB_LANE_PLAYLIST_UPDATE, &playlist_update),
        (JOB_LANE_LIBRARY_SCAN, &library_scan),
        (JOB_LANE_GEOIP_UPDATE, &geoip_update),
        (JOB_LANE_IMDB_RATINGS_UPDATE, &imdb_ratings_update),
        (JOB_LANE_PLUGIN_TASK, &plugin_task),
        (JOB_LANE_ALIAS_ACCOUNT_CHECK, &alias_account_check),
    ];

    {
        let jobs = jobs_config(lanes.map(|(_, state)| &state.form));
        let modified = lanes.iter().any(|(_, state)| state.modified);
        use_emit_mapped((jobs, modified), config_view_ctx.on_form_change.clone(), |(jobs, modified)| {
            ConfigForm::Jobs(modified, jobs)
        });
    }

    {
        let states = lanes.map(|(_, state)| state.clone());
        // An absent block is every lane on its own defaults, the plugin task lane included.
        let stored = config_ctx.config.as_ref().and_then(|c| c.config.jobs.clone()).unwrap_or_default();

        use_effect_with((stored, *config_view_ctx.edit_mode), move |(stored, _mode)| {
            for (state, (_, lane_config)) in states.iter().zip(stored.lanes()) {
                state.dispatch(JobLaneConfigFormAction::SetAll(lane_config.clone()));
            }
            || ()
        });
    }

    let edit_mode = *config_view_ctx.edit_mode;
    html! {
      <div class="tp__jobs-config-view tp__config-view-page">
        <div class="tp__config-view-page__title">{translate.t(ConfigPage::Jobs.title_key())}</div>
        <div class="tp__jobs-config-view__body tp__config-view-page__body">
            { for lanes.iter().map(|(lane, state)| html! {
                <JobLaneConfigCard key={*lane} lane={*lane} state={(*state).clone()} edit_mode={edit_mode} parallel_mode={parallel_mode} />
            }) }
        </div>
      </div>
    }
}

#[cfg(test)]
mod parallel_mode_tests {
    use super::parallel_mode_blocks;
    use shared::model::{JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK};

    #[test]
    fn only_the_playlist_lane_waits_for_parallel_mode() {
        assert!(parallel_mode_blocks(JOB_LANE_PLAYLIST_UPDATE, false));
        assert!(!parallel_mode_blocks(JOB_LANE_PLAYLIST_UPDATE, true));
        assert!(!parallel_mode_blocks(JOB_LANE_PLUGIN_TASK, false));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        jobs_config, lane_field_id, lane_number_from_input, lane_rule_info_key, max_parallel_info_key, zero_means,
        INFO_MAX_PARALLEL, INFO_PLUGIN_TASK_LANE, INFO_SERIAL_LANE,
    };
    use shared::model::{
        JobLaneConfigDto, JobsConfigDto, DEFAULT_PLUGIN_TASK_MAX_PARALLEL, JOB_LANES, JOB_LANE_ALIAS_ACCOUNT_CHECK,
        JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE,
        JOB_LANE_PLUGIN_TASK,
    };

    #[test]
    fn zero_switches_the_limit_off() {
        assert_eq!(zero_means(0, "never".to_string()), "never");
        assert_eq!(zero_means(600, "never".to_string()), "600");
    }

    #[test]
    fn every_form_lands_in_its_own_lane() {
        let lane = |queue_size| JobLaneConfigDto { queue_size, ..JobLaneConfigDto::default() };
        let (playlist, library, geoip, imdb, plugin, alias) =
            (lane(10), lane(20), lane(30), lane(40), lane(50), lane(60));
        let jobs = jobs_config([&playlist, &library, &geoip, &imdb, &plugin, &alias]);
        assert_eq!(
            jobs,
            JobsConfigDto {
                playlist_update: playlist,
                library_scan: library,
                geoip_update: geoip,
                imdb_ratings_update: imdb,
                plugin_task: plugin,
                alias_account_check: alias,
            }
        );
        let order: Vec<&str> = jobs.lanes().into_iter().map(|(name, _)| name).collect();
        assert_eq!(order, JOB_LANES, "the cards follow the lane order");
    }

    #[test]
    fn forms_on_each_lanes_own_defaults_are_the_default_block() {
        let defaults = JOB_LANES.map(JobLaneConfigDto::default_for);
        let jobs = jobs_config(defaults.each_ref());
        assert!(jobs.is_default(), "untouched forms must store no `jobs:` block");
        assert_eq!(jobs.plugin_task.max_parallel, DEFAULT_PLUGIN_TASK_MAX_PARALLEL);

        // The generic default is a change for the plugin task lane, so it must be stored.
        let serial_plugin = jobs_config([
            &defaults[0],
            &defaults[1],
            &defaults[2],
            &defaults[3],
            &JobLaneConfigDto::default(),
            &defaults[5],
        ]);
        assert!(!serial_plugin.is_default());
        assert!(!serial_plugin.plugin_task.is_plugin_task_default());
    }

    #[test]
    fn only_the_playlist_lane_promises_parallel_runs_without_a_rule_of_its_own() {
        assert_eq!(max_parallel_info_key(JOB_LANE_PLAYLIST_UPDATE), INFO_MAX_PARALLEL);
        assert_eq!(lane_rule_info_key(JOB_LANE_PLAYLIST_UPDATE), None);
        for lane in
            [JOB_LANE_LIBRARY_SCAN, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_ALIAS_ACCOUNT_CHECK]
        {
            assert_eq!(max_parallel_info_key(lane), INFO_SERIAL_LANE, "{lane}");
            assert_eq!(lane_rule_info_key(lane), Some(INFO_SERIAL_LANE), "{lane}");
        }
        assert_eq!(max_parallel_info_key(JOB_LANE_PLUGIN_TASK), INFO_PLUGIN_TASK_LANE);
        assert_eq!(lane_rule_info_key(JOB_LANE_PLUGIN_TASK), Some(INFO_PLUGIN_TASK_LANE));
    }

    #[test]
    fn every_lane_field_has_its_own_id_and_the_shared_explanation() {
        let ids: Vec<String> = JOB_LANES.iter().map(|lane| lane_field_id(lane, "queue_size")).collect();
        assert_eq!(ids[1], "LIBRARY_SCAN.JOB_LANE_CONFIG.QUEUE_SIZE");
        assert_eq!(ids[4], "PLUGIN_TASK.JOB_LANE_CONFIG.QUEUE_SIZE");
        for (index, id) in ids.iter().enumerate() {
            assert!(id.ends_with(".JOB_LANE_CONFIG.QUEUE_SIZE"));
            assert!(!ids[index + 1..].contains(id), "{id} is used twice");
        }
    }

    #[test]
    fn lane_number_from_input_maps_empty_to_zero_and_saturates_oversized_values() {
        assert_eq!(lane_number_from_input::<u32>(None), 0);
        assert_eq!(lane_number_from_input::<u32>(Some(42)), 42);
        assert_eq!(lane_number_from_input::<u8>(Some(999)), u8::MAX);
        assert_eq!(lane_number_from_input::<u16>(Some(u64::from(u32::MAX))), u16::MAX);
        assert_eq!(lane_number_from_input::<u32>(Some(u64::MAX)), u32::MAX);
    }
}
