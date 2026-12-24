use crate::app::components::{
    BlockInstance, ConfigInputView, ConfigOutputView, ConfigTargetView, EditMode, EpgSourceView, PluginInputView,
    SourceEditorContext,
};
use yew::{classes, component, html, use_context, use_effect_with, use_state, Html};

#[component]
pub fn SourceEditorForm() -> Html {
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");
    let visible = use_state(|| false);
    let is_active = matches!(*source_editor_ctx.edit_mode, EditMode::Active(_));

    {
        let visible_set = visible.clone();
        use_effect_with(is_active, move |is_active| {
            if *is_active {
                visible_set.set(true);
            } else {
                visible_set.set(false);
            }
        });
    }

    html! {
        <div class={classes!("tp__source-editor-form-wrapper", if *visible { "active" } else { "" }) }>
            {
                if let EditMode::Active(block) = &*source_editor_ctx.edit_mode {
                    match &block.instance {
                        // A plugin input shows only the fields the host owns plus the forms its
                        // plugin ships; the built-in downloader form does not apply to it.
                        BlockInstance::Input(input) if input.input_type.is_plugin() => html! {
                            <PluginInputView block_id={block.id} input={Some(input.clone())} allow_write={source_editor_ctx.allow_write} />
                        },
                        BlockInstance::Input(input) => html! { <ConfigInputView block_id={block.id} input={Some(input.clone())} allow_write={source_editor_ctx.allow_write}></ConfigInputView> },
                        BlockInstance::Target(target) => html! { <ConfigTargetView key={block.id.to_string()} block_id={block.id} target={Some(target.clone())} allow_write={source_editor_ctx.allow_write} music_only={source_editor_ctx.target_music_only}></ConfigTargetView> },
                        BlockInstance::Output(output) => html! { <ConfigOutputView block_id={block.id} output={Some(output.clone())} allow_write={source_editor_ctx.allow_write}></ConfigOutputView> },
                        BlockInstance::EpgSource(source) => html! { <EpgSourceView block_id={block.id} source={source.clone()} allow_write={source_editor_ctx.allow_write} /> },
                    }
                } else {
                    html!{}
                }
            }
        </div>
    }
}
