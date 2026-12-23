use crate::{
    app::components::{AppIcon, BlockInstance, EditMode, SourceEditorContext, TextButton},
    i18n::use_translation,
};
use yew::{classes, component, html, use_context, AttrValue, Callback, Children, Html, MouseEvent, Properties};

/// One page of an editor form and its entry in the page list.
#[derive(Clone, Debug, PartialEq)]
pub struct FormSection {
    pub id: String,
    pub title: String,
    pub icon: String,
}

impl FormSection {
    pub fn new(id: impl ToString, title: String, icon: &str) -> Self {
        Self { id: id.to_string(), title, icon: icon.to_string() }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct EditorFormShellProps {
    /// Suffix of the button names, `cancel_<name>` and `apply_<name>`.
    pub name: AttrValue,
    /// Without at least two sections there is no page list.
    #[prop_or_default]
    pub sections: Vec<FormSection>,
    #[prop_or_default]
    pub active: String,
    #[prop_or_default]
    pub on_select: Callback<(String, MouseEvent)>,
    /// A nested form is open. It has to be closed before the page can change or the block is applied.
    #[prop_or_default]
    pub busy: bool,
    pub allow_write: bool,
    pub on_cancel: Callback<String>,
    pub on_apply: Callback<String>,
    /// Shown beside the buttons, for example why the form was not applied.
    #[prop_or_default]
    pub message: Html,
    pub children: Children,
}

fn instance_name(instance: &BlockInstance) -> String {
    match instance {
        BlockInstance::Input(input) => input.name.to_string(),
        BlockInstance::Target(target) => target.name.clone(),
        BlockInstance::EpgSource(source) => source.name.clone(),
        BlockInstance::Output(_) => String::new(),
    }
}

/// The frame all block forms share: what is edited, the pages, the fields and the buttons.
#[component]
pub fn EditorFormShell(props: &EditorFormShellProps) -> Html {
    let translate = use_translation();
    let edited = use_context::<SourceEditorContext>().and_then(|ctx| match &*ctx.edit_mode {
        EditMode::Active(block) => Some((block.block_type, instance_name(&block.instance))),
        EditMode::Inactive => None,
    });

    html! {
        <div class="tp__source-editor-form">
            if let Some((block_type, name)) = edited {
                <div class="tp__source-editor-form__header">
                    <h2>{ translate.t(&format!("SOURCE_EDITOR.BRICK_{block_type}")) }</h2>
                    if !name.is_empty() {
                        <span class="tp__source-editor-form__name">{ name }</span>
                    }
                </div>
            }
            <div class="tp__source-editor-form__content">
                if props.sections.len() > 1 {
                    <nav class={classes!("tp__source-editor-form__sections", props.busy.then_some("disabled"))}>
                        { for props.sections.iter().map(|section| {
                            let active = section.id == props.active;
                            let onclick = {
                                let on_select = props.on_select.clone();
                                let id = section.id.clone();
                                Callback::from(move |event: MouseEvent| on_select.emit((id.clone(), event)))
                            };
                            html! {
                                <button
                                    key={section.id.clone()}
                                    type="button"
                                    class={classes!("tp__source-editor-form__section", active.then_some("active"))}
                                    aria-current={active.then_some("page")}
                                    disabled={props.busy}
                                    {onclick}
                                >
                                    <AppIcon name={section.icon.clone()} />
                                    <span>{ section.title.clone() }</span>
                                </button>
                            }
                        }) }
                    </nav>
                }
                <div class="tp__source-editor-form__body">{ props.children.clone() }</div>
            </div>
            // The nested form brings its own buttons.
            if !props.busy {
                <div class="tp__source-editor-form__toolbar">
                    { props.message.clone() }
                    <TextButton class="secondary" name={format!("cancel_{}", props.name)}
                        icon="Cancel" title={translate.t("LABEL.CANCEL")} onclick={props.on_cancel.clone()} />
                    if props.allow_write {
                        <TextButton class="primary" name={format!("apply_{}", props.name)}
                            icon="Accept" title={translate.t("LABEL.OK")} onclick={props.on_apply.clone()} />
                    }
                </div>
            }
        </div>
    }
}
