use super::layout::PLUGIN_TILE_WIDTH;
use crate::{
    app::components::{AppIcon, Block, BlockId, BlockInstance, BlockType, PluginSlot, PortStatus},
    html_if,
    i18n::use_translation,
};
use shared::{
    model::{ConfigInputDto, PluginSlotDto},
    utils::BATCH_SCHEME_PREFIX,
};
use web_sys::{HtmlElement, MouseEvent, TouchEvent};
use yew::{
    classes, component, html, use_effect_with, use_mut_ref, use_node_ref, Callback, Html, Properties, TargetCast,
};

const DOUBLE_TAP_THRESHOLD_MS: f64 = 320.0;

/// An input that stands for several accounts: listed as aliases or read from a batch file.
fn is_batch_input(input: &ConfigInputDto) -> bool {
    input.input_type.is_batch()
        || input.url.trim().starts_with(BATCH_SCHEME_PREFIX)
        || input.aliases.as_ref().is_some_and(|aliases| !aliases.is_empty())
}

fn is_span_target<E: TargetCast>(e: &E) -> bool {
    e.target_dyn_into::<web_sys::Element>().is_some_and(|target| target.tag_name().eq_ignore_ascii_case("span"))
}

#[derive(Properties, PartialEq)]
pub struct BlockProps {
    pub(crate) block: Block,
    pub(crate) zoom_factor: f32,
    pub(crate) edited: bool,
    pub(crate) selected: bool,
    pub(crate) delete_mode: bool,
    pub(crate) delete_block: Callback<BlockId>,
    pub(crate) port_status: PortStatus,
    pub(crate) on_edit: Callback<BlockId>,
    pub(crate) on_mouse_down: Callback<(BlockId, MouseEvent)>,
    pub(crate) on_touch_start: Callback<(BlockId, TouchEvent)>,
    pub(crate) on_connection_drop: Callback<BlockId>,  // to_id
    pub(crate) on_connection_start: Callback<BlockId>, // from_id
    /// A plugin block: the name of the plugin it runs on, shown instead of the
    /// generic "Plugin" type.
    #[prop_or_default]
    pub(crate) plugin_label: Option<String>,
    /// A plugin block whose plugin cannot run: why, already localized.
    #[prop_or_default]
    pub(crate) plugin_issue: Option<String>,
    /// A media mismatch warning for this block, already localized. The
    /// plugin issue keeps its badge when both are set.
    #[prop_or_default]
    pub(crate) warning: Option<String>,
}

#[derive(Properties, PartialEq)]
pub struct PluginTileProps {
    /// Screen position of the tile, as for a block (pan applied, zoom not).
    pub position: (f32, f32),
    pub zoom_factor: f32,
}

/// The canvas block of the plugins that contribute to the `source-editor-tile`
/// slot. It is placed like a graph block and scales with the canvas, but it has
/// no ports and is not part of the saved sources.
#[component]
pub fn PluginTileView(props: &PluginTileProps) -> Html {
    let (x, y) = props.position;
    let style = format!(
        "position:absolute;top:0;left:0;width:{PLUGIN_TILE_WIDTH}px;\
         transform:translate3d({x}px,{y}px,0) scale({});transform-origin:top left",
        props.zoom_factor
    );
    html! {
        <div class="tp__source-editor__plugin-tile no-select" style={style}>
            <PluginSlot slot={PluginSlotDto::SourceEditorTile} />
        </div>
    }
}

#[component]
pub fn BlockView(props: &BlockProps) -> Html {
    let translate = use_translation();

    let delete_mode = props.delete_mode;
    let delete_block = props.delete_block.clone();
    let block = &props.block;
    let port_status = props.port_status;
    let block_ref = use_node_ref();

    let block_id = block.id;
    let block_type = block.block_type;
    let from_id = block_id;
    let to_id = block_id;

    let has_input_port = block_type.has_input_port();
    let has_output_port = block_type.has_output_port();

    let port_style = match port_status {
        PortStatus::Valid => "tp__source-editor__block-port--valid",
        PortStatus::Invalid => "tp__source-editor__block-port--invalid",
        _ => "",
    };

    let handle_mouse_down = {
        let on_block_mouse_down = props.on_mouse_down.clone();
        Callback::from(move |e: MouseEvent| {
            e.prevent_default();
            if is_span_target(&e) {
                return;
            }
            e.stop_propagation();
            on_block_mouse_down.emit((block_id, e));
        })
    };

    let handle_edit = {
        let on_edit = props.on_edit.clone();
        Callback::from(move |_| on_edit.emit(block_id))
    };
    let handle_touch_start = {
        let on_block_touch_start = props.on_touch_start.clone();
        Callback::from(move |e: TouchEvent| {
            if is_span_target(&e) {
                return;
            }
            e.stop_propagation();
            on_block_touch_start.emit((block_id, e));
        })
    };
    let last_touch_end_ts = use_mut_ref(|| None::<f64>);
    let handle_touch_end = {
        let on_edit = props.on_edit.clone();
        let last_touch_end_ts = last_touch_end_ts.clone();
        Callback::from(move |e: TouchEvent| {
            if is_span_target(&e) {
                return;
            }

            let mut last_touch_end_ts = last_touch_end_ts.borrow_mut();
            if e.touches().length() > 0 || e.changed_touches().length() != 1 {
                *last_touch_end_ts = None;
                return;
            }
            let now = web_sys::js_sys::Date::now();
            if let Some(prev) = *last_touch_end_ts {
                if now - prev <= DOUBLE_TAP_THRESHOLD_MS {
                    *last_touch_end_ts = None;
                    on_edit.emit(block_id);
                    return;
                }
            }
            *last_touch_end_ts = Some(now);
        })
    };
    {
        let block_ref = block_ref.clone();
        let position = block.position;
        let zoom_factor = props.zoom_factor;
        use_effect_with((position, zoom_factor), move |((x, y), zoom_factor)| {
            if let Some(el) = block_ref.cast::<HtmlElement>() {
                let _ =
                    el.style().set_property("transform", &format!("translate3d({x}px, {y}px, 0) scale({zoom_factor})"));
                let _ = el.style().set_property("transform-origin", "top left");
            }
        });
    }

    let type_label = props.plugin_label.clone().unwrap_or_else(|| {
        if block_type == BlockType::InputMediaServer {
            if let BlockInstance::Input(dto) = &block.instance {
                return translate.t(super::input_form::media_server_flavor_label_key(dto.input_type));
            }
        }
        translate.t(&format!("SOURCE_EDITOR.BRICK_{block_type}"))
    });
    let title = match &block.instance {
        BlockInstance::Input(dto) if dto.name.is_empty() => dto
            .aliases
            .as_ref()
            .and_then(|aliases| aliases.first())
            .map_or_else(String::new, |alias| alias.name.to_string()),
        BlockInstance::Input(dto) => dto.name.to_string(),
        BlockInstance::Target(dto) => dto.name.clone(),
        BlockInstance::EpgSource(dto) => dto.name.clone(),
        BlockInstance::Output(_) => String::new(),
    };
    let named = !title.is_empty();
    let title = if named { title } else { type_label.clone() };

    // The second line: the type of a named block, what kind of block it is otherwise.
    let mut notes = Vec::new();
    if named {
        notes.push(type_label);
    }
    if matches!(block.instance, BlockInstance::Output(_)) {
        notes.push(translate.t("LABEL.OUTPUT"));
    }
    let sub_label = notes.join(" \u{b7} ");

    let batch_badge = match &block.instance {
        BlockInstance::Input(dto) if is_batch_input(dto) => {
            let batch = translate.t("LABEL.BATCH");
            Some(match dto.aliases.as_ref().map_or(0, Vec::len) {
                0 => batch,
                count => format!("{batch} +{count}"),
            })
        }
        _ => None,
    };

    let plugin_issue = props.plugin_issue.clone();
    let warning = if plugin_issue.is_some() { None } else { props.warning.clone() };
    let tooltip = match (&plugin_issue, &warning) {
        (Some(issue), _) => format!("{title}\n{issue}"),
        (None, Some(warning)) => format!("{title}\n{warning}"),
        (None, None) => title.clone(),
    };

    html! {
        <div id={format!("block-{block_id}")} class={format!("tp__source-editor__block no-select tp__source-editor__block-{}{}{}{}", block_type, if props.edited {" tp__source-editor__block-editing"} else {""}, if props.selected {" tp__source-editor__block-selected"} else {""}, if plugin_issue.is_some() {" tp__source-editor__block--plugin-issue"} else {""})}
              ref={block_ref} title={tooltip}>
            if delete_mode {
                <div class="tp__source-editor__block-delete" onclick={Callback::from(move |_| delete_block.emit(block_id))}>
                    <AppIcon name="Delete" />
                </div>
            }
            <div class="tp__source-editor__block-content" onmousedown={handle_mouse_down} ontouchstart={handle_touch_start} ontouchend={handle_touch_end} ondblclick={handle_edit}>
                // A `div`, not a `span`: a span target is a port and does not start a block drag.
                if let Some(issue) = plugin_issue {
                    <div class="tp__source-editor__block-issue" role="img" aria-label={issue.clone()} title={issue}>{"!"}</div>
                }
                if let Some(warning) = warning {
                    <div class="tp__source-editor__block-issue tp__source-editor__block-warning" role="img" aria-label={warning.clone()} title={warning}>{"!"}</div>
                }
                <div class={"tp__source-editor__block-content-body"}>
                    <div class="tp__source-editor__block-label">
                        { title }
                    </div>
                    if !sub_label.is_empty() {
                        <div class="tp__source-editor__block-sub-label">{ sub_label }</div>
                    }
                </div>
                if let Some(badge) = batch_badge {
                    <div class="tp__source-editor__block-badge">{ badge }</div>
                }

               {html_if!(has_input_port, {
                // Left port
                <span
                    class={classes!("tp__source-editor__block-port", "tp__source-editor__block-port--left", port_style)}
                    onmouseup={{
                        let on_connection_drop = props.on_connection_drop.clone();
                        Callback::from(move |e: MouseEvent| {
                           e.prevent_default();
                           e.stop_propagation();
                           on_connection_drop.emit(to_id);
                       })
                    }} />
                })}

               {html_if!(has_output_port, {
                // Right port
                <span
                    class="tp__source-editor__block-port tp__source-editor__block-port--right"
                    onmousedown={{
                        let on_connection_start = props.on_connection_start.clone();
                        Callback::from(move |e: MouseEvent| {
                           e.prevent_default();
                           e.stop_propagation();
                           on_connection_start.emit(from_id);
                        })
                    }} />
                })}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{ConfigInputAliasDto, InputType};

    #[test]
    fn an_input_with_aliases_or_a_batch_file_is_a_batch() {
        let plain = ConfigInputDto { url: "http://provider.example".to_string(), ..Default::default() };
        assert!(!is_batch_input(&plain));
        assert!(!is_batch_input(&ConfigInputDto { aliases: Some(Vec::new()), ..plain.clone() }));
        assert!(is_batch_input(&ConfigInputDto {
            aliases: Some(vec![ConfigInputAliasDto::default()]),
            ..plain.clone()
        }));
        assert!(is_batch_input(&ConfigInputDto { url: "batch://accounts.csv".to_string(), ..plain.clone() }));
        assert!(is_batch_input(&ConfigInputDto { input_type: InputType::XtreamBatch, ..plain }));
    }
}
