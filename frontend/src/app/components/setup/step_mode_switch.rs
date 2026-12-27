use super::{setup_easy::easy_fits, setup_helpers::switch_setup_mode};
use crate::{
    app::components::{SetupContext, SetupMode, TextButton},
    i18n::use_translation,
};
use yew::prelude::*;

/// The mode switch of the wizard toolbar. In Expert mode it shows only while the
/// entries fit the short Easy forms.
#[component]
pub fn ModeSwitchButton() -> Html {
    let setup_ctx = use_context::<SetupContext>().expect("Setup context not found");
    let translate = use_translation();

    if *setup_ctx.is_submitting || *setup_ctx.is_completed {
        return html! {};
    }

    match *setup_ctx.mode {
        SetupMode::Easy => {
            let setup_ctx = setup_ctx.clone();
            let onclick = Callback::from(move |_| switch_setup_mode(&setup_ctx, SetupMode::Expert));
            html! {
                <TextButton
                    name="setup_mode_expert"
                    icon="Settings"
                    title={translate.t("SETUP.LABEL.EXPERT_MODE")}
                    onclick={onclick}
                />
            }
        }
        SetupMode::Expert => {
            if easy_fits(&setup_ctx.sources, &setup_ctx.api_users) {
                let setup_ctx = setup_ctx.clone();
                let onclick = Callback::from(move |_| switch_setup_mode(&setup_ctx, SetupMode::Easy));
                html! {
                    <TextButton
                        name="setup_mode_easy"
                        title={translate.t("SETUP.LABEL.EASY_MODE")}
                        onclick={onclick}
                    />
                }
            } else {
                html! {}
            }
        }
    }
}
