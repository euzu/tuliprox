use super::layout::PLUGIN_TILE_WIDTH;
use crate::{
    app::components::{Block, BlockId, BlockInstance, BlockType, PluginSlot, PortStatus},
    html_if,
    i18n::use_translation,
};
use shared::model::{BlockHealthInfo, BlockHealthState, PluginSlotDto};
use web_sys::{HtmlElement, MouseEvent, TouchEvent};
use yew::{
    classes, component, html, use_effect_with, use_mut_ref, use_node_ref, Callback, Html, Properties, TargetCast,
};

const DOUBLE_TAP_THRESHOLD_MS: f64 = 320.0;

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
    /// Last known health of an input or EPG source block, shown as a status dot.
    #[prop_or_default]
    pub(crate) health: Option<BlockHealthInfo>,
}

fn health_state_class(state: BlockHealthState) -> &'static str {
    match state {
        BlockHealthState::Unknown => "unknown",
        BlockHealthState::Ok => "ok",
        BlockHealthState::Degraded => "degraded",
        BlockHealthState::Error => "error",
        BlockHealthState::Updating => "updating",
    }
}

fn health_tooltip(health: &BlockHealthInfo) -> String {
    let mut lines = vec![health.summary_label.clone()];
    lines.extend(health.details.iter().cloned());
    lines.join("\n")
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
    let (title, show_type, is_batch) = {
        let (dto_title, show_type, is_batch) = match &block.instance {
            BlockInstance::Input(dto) => dto.aliases.as_ref().map_or((dto.name.to_string(), true, false), |a| {
                if a.is_empty() {
                    (dto.name.to_string(), true, false)
                } else {
                    (if dto.name.is_empty() { a[0].name.to_string() } else { dto.name.to_string() }, true, true)
                }
            }),
            BlockInstance::Target(dto) => (dto.name.clone(), true, false),
            BlockInstance::Output(_output) => (type_label.clone(), false, false),
            BlockInstance::EpgSource(dto) => (dto.name.to_string(), true, false),
        };
        if dto_title.is_empty() {
            (type_label.clone(), false, is_batch)
        } else {
            (dto_title, show_type, is_batch)
        }
    };

    let plugin_issue = props.plugin_issue.clone();
    let tooltip = plugin_issue.as_ref().map_or_else(|| title.clone(), |issue| format!("{title}\n{issue}"));

    html! {
        <div id={format!("block-{block_id}")} class={format!("tp__source-editor__block no-select tp__source-editor__block-{}{}{}{}", block_type, if props.edited {" tp__source-editor__block-editing"} else {""}, if props.selected {" tp__source-editor__block-selected"} else {""}, if plugin_issue.is_some() {" tp__source-editor__block--plugin-issue"} else {""})}
              ref={block_ref} title={tooltip}>
            <div class={"tp__source-editor__block-header"}>
                // Block handle (drag)
                <div class="tp__source-editor__block-handle" onmousedown={handle_mouse_down.clone()} ontouchstart={handle_touch_start.clone()} />
                // A `div`, not a `span`: a span target is a port and does not start a block drag.
                if let Some(health) = props.health.as_ref().filter(|health| health.state != BlockHealthState::Unknown) {
                    <div class={classes!("tp__source-editor__block-health", format!("tp__source-editor__block-health--{}", health_state_class(health.state)))}
                        role="img" aria-label={health.summary_label.clone()} title={health_tooltip(health)} />
                }
                // Delete button for block
                {
                    html_if!(delete_mode, {
                        <div class={"tp__source-editor__block-header-actions"}>
                        <div class="tp__source-editor__block-delete" onclick={
                            Callback::from(move |_| delete_block.emit(block_id))
                        }></div>
                        </div>
                    })
                }
            </div>
            <div class={if is_batch { "tp__source-editor__block-content  tp__source-editor__block-batch" } else { "tp__source-editor__block-content" }} onmousedown={handle_mouse_down} ontouchstart={handle_touch_start} ontouchend={handle_touch_end} ondblclick={handle_edit}>
                // A `div`, not a `span`: a span target is a port and does not start a block drag.
                if let Some(issue) = plugin_issue {
                    <div class="tp__source-editor__block-issue" role="img" aria-label={issue.clone()} title={issue}>{"!"}</div>
                }
                <div class={"tp__source-editor__block-content-body"}>
                    <div class="tp__source-editor__block-label">
                        { title }
                    </div>
                    {
                        html_if!(show_type, {
                          <span class="tp__source-editor__block-sub-label">{type_label.clone()}</span>
                        })
                    }
                </div>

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
           {html_if!(is_batch, {
                <div class="tp__source-editor__block-batch-banner">
                 <div class="tp__source-editor__block-batch-banner-label">{"batch"}</div>
                </div>
           })}
        </div>
    }
}
