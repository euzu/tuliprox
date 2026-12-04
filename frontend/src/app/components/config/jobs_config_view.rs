use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                use_emit_config_form,
            },
            AppIcon, Card,
        },
        context::ConfigContext,
    },
    config_field, config_field_bool, config_field_child, edit_field_bool, edit_field_number_u16, edit_field_number_u32,
    edit_field_number_u8, generate_form_reducer,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::{JobLaneConfigDto, JobsConfigDto, JOB_LANE_PLAYLIST_UPDATE};
use yew::prelude::*;

const LABEL_PLAYLIST_UPDATE_QUEUE: &str = "JOBS.CONFIG.PLAYLIST_UPDATE_QUEUE";
const LABEL_QUEUE_SIZE: &str = "JOBS.CONFIG.QUEUE_SIZE";
const LABEL_HISTORY_SIZE: &str = "JOBS.CONFIG.HISTORY_SIZE";
const LABEL_MAX_PARALLEL: &str = "JOBS.CONFIG.MAX_PARALLEL";
const LABEL_PENDING_TTL_SECS: &str = "JOBS.CONFIG.PENDING_TTL_SECS";
const LABEL_PER_SOURCE_LIMIT: &str = "JOBS.CONFIG.PER_SOURCE_LIMIT";
const LABEL_PERSIST_PENDING: &str = "JOBS.CONFIG.PERSIST_PENDING";
const LABEL_NEVER: &str = "JOBS.CONFIG.NEVER";
const LABEL_NO_LIMIT: &str = "JOBS.CONFIG.NO_LIMIT";
const INFO_MAX_PARALLEL: &str = "JOBS.CONFIG.MAX_PARALLEL_INFO";
const INFO_ZERO_VALUES: &str = "JOBS.CONFIG.ZERO_VALUES_INFO";

generate_form_reducer!(
    state: JobLaneConfigFormState { form: JobLaneConfigDto },
    action_name: JobLaneConfigFormAction,
    fields {
        QueueSize => queue_size: u16,
        HistorySize => history_size: u16,
        MaxParallel => max_parallel: u8,
        PendingTtlSecs => pending_ttl_secs: u32,
        PerSourceLimit => per_source_limit: u16,
        PersistPending => persist_pending: bool,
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

#[component]
pub fn JobsConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");

    let form_state: UseReducerHandle<JobLaneConfigFormState> =
        use_default_form_reducer!(JobLaneConfigFormState { form: JobLaneConfigDto::default() });

    {
        use_emit_config_form(&form_state, config_view_ctx.on_form_change.clone(), |modified, playlist_update| {
            ConfigForm::Jobs(modified, JobsConfigDto { playlist_update })
        });
    }

    {
        let form_state = form_state.clone();
        let lane_config =
            config_ctx.config.as_ref().and_then(|c| c.config.jobs.as_ref()).map(|jobs| jobs.playlist_update.clone());

        use_effect_with((lane_config, *config_view_ctx.edit_mode), move |(lane_cfg, _mode)| {
            form_state.dispatch(JobLaneConfigFormAction::SetAll(lane_cfg.clone().unwrap_or_default()));
            || ()
        });
    }

    let validation_error = form_state.form.validate(JOB_LANE_PLAYLIST_UPDATE).err();

    let render_hint = |key: &str| {
        html! {
            <div class="tp__jobs-config-view__hint">
                <AppIcon name="Help"/>
                <span>{translate.t(key)}</span>
            </div>
        }
    };

    let render_view_mode = || {
        let lane_state = form_state.clone();
        html! {
            <Card class="tp__config-view__card">
                <h1>{translate.t(LABEL_PLAYLIST_UPDATE_QUEUE)}</h1>
                { config_field!(lane_state.form, translate.t(LABEL_QUEUE_SIZE), queue_size) }
                { config_field!(lane_state.form, translate.t(LABEL_HISTORY_SIZE), history_size) }
                { config_field!(lane_state.form, translate.t(LABEL_MAX_PARALLEL), max_parallel) }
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
                { config_field_bool!(lane_state.form, translate.t(LABEL_PERSIST_PENDING), persist_pending) }
            </Card>
        }
    };

    let render_edit_mode = || {
        html! {
            <Card class="tp__config-view__card">
                <h1>{translate.t(LABEL_PLAYLIST_UPDATE_QUEUE)}</h1>
                { edit_field_number_u16!(form_state, translate.t(LABEL_QUEUE_SIZE), queue_size, JobLaneConfigFormAction::QueueSize) }
                { edit_field_number_u16!(form_state, translate.t(LABEL_HISTORY_SIZE), history_size, JobLaneConfigFormAction::HistorySize) }
                { edit_field_number_u8!(form_state, translate.t(LABEL_MAX_PARALLEL), max_parallel, JobLaneConfigFormAction::MaxParallel) }
                { render_hint(INFO_MAX_PARALLEL) }
                { edit_field_number_u32!(form_state, translate.t(LABEL_PENDING_TTL_SECS), pending_ttl_secs, JobLaneConfigFormAction::PendingTtlSecs) }
                { edit_field_number_u16!(form_state, translate.t(LABEL_PER_SOURCE_LIMIT), per_source_limit, JobLaneConfigFormAction::PerSourceLimit) }
                { render_hint(INFO_ZERO_VALUES) }
                { edit_field_bool!(form_state, translate.t(LABEL_PERSIST_PENDING), persist_pending, JobLaneConfigFormAction::PersistPending) }
                {
                    if let Some(error) = validation_error.as_ref() {
                        html! { <div class="tp__error-text" role="alert">{error.clone()}</div> }
                    } else {
                        html! {}
                    }
                }
            </Card>
        }
    };

    html! {
      <div class="tp__jobs-config-view tp__config-view-page">
        <div class="tp__config-view-page__title">{translate.t(ConfigPage::Jobs.title_key())}</div>
        <div class="tp__jobs-config-view__body tp__config-view-page__body">
        {
           if *config_view_ctx.edit_mode {
              render_edit_mode()
           } else {
              render_view_mode()
           }
        }
        </div>
      </div>
    }
}

#[cfg(test)]
mod tests {
    use super::zero_means;

    #[test]
    fn zero_switches_the_limit_off() {
        assert_eq!(zero_means(0, "never".to_string()), "never");
        assert_eq!(zero_means(600, "never".to_string()), "600");
    }
}
