use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                use_emit_config_form,
            },
            Card, FilterInput,
        },
        context::ConfigContext,
    },
    config_field, config_field_child, config_field_optional, edit_field_number_u16, generate_form_reducer,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::WebPlayerConfigDto;
use yew::prelude::*;

const LABEL_MAX_STREAMS: &str = "LABEL.MAX_STREAMS";
const LABEL_MAX_CONVERSIONS: &str = "LABEL.MAX_CONVERSIONS";
const LABEL_PROGRESS_FILTER: &str = "LABEL.PROGRESS_FILTER";
const HELP_PROGRESS_FILTER: &str = "WEB_PLAYER_CONFIG.PROGRESS_FILTER";

generate_form_reducer!(
    state: WebPlayerConfigFormState { form: WebPlayerConfigDto },
    action_name: WebPlayerConfigFormAction,
    fields {
        MaxStreams => max_streams: u16,
        MaxConversions => max_conversions: u16,
        ProgressFilter => progress_filter: Option<String>,
    }
);

#[component]
pub fn WebPlayerConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");

    let form_state: UseReducerHandle<WebPlayerConfigFormState> =
        use_default_form_reducer!(WebPlayerConfigFormState { form: WebPlayerConfigDto::default() });

    use_emit_config_form(&form_state, config_view_ctx.on_form_change.clone(), ConfigForm::WebPlayer);

    {
        let form_state = form_state.clone();
        let web_player_cfg = config_ctx.config.as_ref().and_then(|c| c.config.web_player.clone());
        use_effect_with((web_player_cfg, *config_view_ctx.edit_mode), move |(cfg, _mode)| {
            form_state.dispatch(WebPlayerConfigFormAction::SetAll(cfg.clone().unwrap_or_default()));
            || ()
        });
    }

    let render_view_mode = || {
        html! {
            <Card class="tp__config-view__card">
                { config_field!(form_state.form, translate.t(LABEL_MAX_STREAMS), max_streams) }
                { config_field!(form_state.form, translate.t(LABEL_MAX_CONVERSIONS), max_conversions) }
                { config_field_optional!(form_state.form, translate.t(LABEL_PROGRESS_FILTER), progress_filter, HELP_PROGRESS_FILTER) }
            </Card>
        }
    };

    let render_edit_mode = || {
        html! {
            <Card class="tp__config-view__card">
                { edit_field_number_u16!(form_state, translate.t(LABEL_MAX_STREAMS), max_streams, WebPlayerConfigFormAction::MaxStreams) }
                { edit_field_number_u16!(form_state, translate.t(LABEL_MAX_CONVERSIONS), max_conversions, WebPlayerConfigFormAction::MaxConversions) }
                { config_field_child!(translate.t(LABEL_PROGRESS_FILTER), HELP_PROGRESS_FILTER, HELP_PROGRESS_FILTER, {
                    let state = form_state.clone();
                    html! { <FilterInput filter={state.form.progress_filter.clone()} on_change={Callback::from(move |value: Option<String>| {
                        state.dispatch(WebPlayerConfigFormAction::ProgressFilter(value.filter(|filter| !filter.trim().is_empty())));
                    })} /> }
                }) }
            </Card>
        }
    };

    html! {
        <div class="tp__web-player-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{ translate.t(ConfigPage::WebPlayer.title_key()) }</div>
            <div class="tp__web-player-config-view__body tp__config-view-page__body">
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
