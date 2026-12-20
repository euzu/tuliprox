use crate::{
    app::components::{BlockId, BlockInstance, Card, EditMode, SourceEditorContext, TextButton},
    i18n::use_translation,
};
use shared::model::{SubsonicTargetOutputDto, TargetOutputDto};
use std::rc::Rc;
use yew::{component, html, use_context, Callback, Html, Properties};

#[derive(Properties, PartialEq, Clone)]
pub struct SubsonicTargetOutputViewProps {
    pub(crate) block_id: BlockId,
    pub(crate) output: Option<Rc<SubsonicTargetOutputDto>>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
}

/// The `subsonic` output has no settings. The form only names what the
/// output does, so the editor keeps the same toolbar shape as the
/// other output forms.
#[component]
pub fn SubsonicTargetOutputView(props: &SubsonicTargetOutputViewProps) -> Html {
    let translate = use_translation();
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");

    let handle_apply = {
        let source_editor_ctx = source_editor_ctx.clone();
        let block_id = props.block_id;
        let output = props.output.clone();
        Callback::from(move |_| {
            let output = output.as_ref().map_or_else(SubsonicTargetOutputDto::default, |dto| dto.as_ref().clone());
            source_editor_ctx
                .on_form_change
                .emit((block_id, BlockInstance::Output(Rc::new(TargetOutputDto::Subsonic(output)))));
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };

    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| {
            source_editor_ctx.edit_mode.set(EditMode::Inactive);
        })
    };

    html! {
        <div class="tp__source-editor-form tp__config-view-page">
            <div class="tp__source-editor-form__toolbar tp__form-page__toolbar">
                <TextButton class="secondary" name="cancel_subsonic_output"
                    icon="Cancel"
                    title={ translate.t("LABEL.CANCEL")}
                    onclick={handle_cancel}></TextButton>
                if props.allow_write {
                    <TextButton class="primary" name="apply_subsonic_output"
                        icon="Accept"
                        title={ translate.t("LABEL.OK")}
                        onclick={handle_apply}></TextButton>
                }
            </div>
            <div class="tp__input-form__body">
                <Card class="tp__config-view__card">
                    <p>{ translate.t("SOURCE_EDITOR.OUTPUT_SUBSONIC_INFO") }</p>
                </Card>
            </div>
        </div>
    }
}
