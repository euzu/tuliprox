use super::{column_order, visible_columns, TableColumn, TablePanelSpec};
use crate::{
    app::components::{
        pointer_reorder::{use_pointer_reorder_with, PointerReorderOptions},
        AppIcon, CustomDialog, FieldLabel, TextButton, ToggleSwitch,
    },
    error::Error,
    hooks::use_service_context,
    i18n::use_translation,
    provider::{use_user_settings, UserSettingsAction},
};
use gloo_events::{EventListener, EventListenerOptions};
use shared::model::TableLayoutPreferencesDto;
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{Element, HtmlElement, ResizeObserver};
use yew::prelude::*;

const COLUMN_ID_ATTR: &str = "data-column-id";

fn full_draft(layout: &TableLayoutPreferencesDto, columns: &[TableColumn]) -> TableLayoutPreferencesDto {
    let mut order = Vec::new();
    for id in &layout.column_order {
        if !order.contains(id) {
            order.push(id.clone());
        }
    }
    for column in columns {
        if !order.iter().any(|id| id == column.id.as_str()) {
            order.push(column.id.to_string());
        }
    }
    TableLayoutPreferencesDto { column_order: order, column_visibility: layout.column_visibility.clone() }
}

fn with_column_order(layout: &TableLayoutPreferencesDto, column_order: Vec<String>) -> TableLayoutPreferencesDto {
    TableLayoutPreferencesDto { column_order, column_visibility: layout.column_visibility.clone() }
}

const PANEL_GUTTER: f64 = 8.0;

#[derive(Clone, Copy)]
struct PanelBounds {
    top: f64,
    left: f64,
    width: f64,
    height: f64,
}

fn panel_position(anchor: PanelBounds, size: (f64, f64), viewport: PanelBounds, rtl: bool) -> (f64, f64) {
    let min_left = viewport.left + PANEL_GUTTER;
    let max_left = (viewport.left + viewport.width - size.0 - PANEL_GUTTER).max(min_left);
    let left_side = anchor.left - size.0 - PANEL_GUTTER;
    let right_side = anchor.left + anchor.width + PANEL_GUTTER;
    let (preferred, alternative) = if rtl { (right_side, left_side) } else { (left_side, right_side) };
    let left = if (min_left..=max_left).contains(&preferred) {
        preferred
    } else if (min_left..=max_left).contains(&alternative) {
        alternative
    } else {
        preferred.clamp(min_left, max_left)
    };
    let min_top = viewport.top + PANEL_GUTTER;
    let max_top = (viewport.top + viewport.height - size.1 - PANEL_GUTTER).max(min_top);
    (anchor.top.clamp(min_top, max_top), left)
}

#[hook]
fn use_panel_anchor(panel_ref: NodeRef, anchor: Option<Element>, on_close: Callback<()>) {
    use_effect_with(anchor, move |anchor| {
        let observed_anchor = anchor.clone();
        let observed_panel = panel_ref.clone();
        let anchor = anchor.clone();
        let update: Rc<dyn Fn()> = Rc::new(move || {
            let Some(anchor) = anchor.as_ref() else {
                return;
            };
            if !anchor.is_connected() {
                on_close.emit(());
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            let Some(panel) = panel_ref.cast::<HtmlElement>() else {
                return;
            };
            let viewport = if let Some(viewport) = window.visual_viewport() {
                PanelBounds {
                    top: viewport.offset_top(),
                    left: viewport.offset_left(),
                    width: viewport.width(),
                    height: viewport.height(),
                }
            } else if let Some(root) = window.document().and_then(|document| document.document_element()) {
                PanelBounds {
                    top: 0.0,
                    left: 0.0,
                    width: f64::from(root.client_width()),
                    height: f64::from(root.client_height()),
                }
            } else {
                return;
            };
            let style = panel.style();
            let _ = style.set_property(
                "--table-columns-max-width",
                &format!("{}px", (viewport.width - 2.0 * PANEL_GUTTER).max(1.0)),
            );
            let _ = style.set_property(
                "--table-columns-max-height",
                &format!("{}px", (viewport.height - 2.0 * PANEL_GUTTER).max(1.0)),
            );
            let bounds = anchor.get_bounding_client_rect();
            let size = panel.get_bounding_client_rect();
            let rtl = window
                .get_computed_style(anchor)
                .ok()
                .flatten()
                .and_then(|style| style.get_property_value("direction").ok())
                .is_some_and(|direction| direction == "rtl");
            let (top, left) = panel_position(
                PanelBounds { top: bounds.top(), left: bounds.left(), width: bounds.width(), height: bounds.height() },
                (size.width(), size.height()),
                viewport,
                rtl,
            );
            let _ = style.set_property("--table-columns-top", &format!("{top}px"));
            let _ = style.set_property("--table-columns-left", &format!("{left}px"));
            let _ = style.set_property("--table-columns-inline-end", "auto");
        });
        update();
        let resize = {
            let update = update.clone();
            Closure::<dyn FnMut(js_sys::Array, ResizeObserver)>::new(move |_, _| update())
        };
        let observer = ResizeObserver::new(resize.as_ref().unchecked_ref()).ok();
        if let Some(observer) = observer.as_ref() {
            if let Some(panel) = observed_panel.cast::<Element>() {
                observer.observe(&panel);
            }
            if let Some(anchor) = observed_anchor {
                observer.observe(&anchor);
            }
        }
        let mut listeners = Vec::new();
        if let Some(window) = web_sys::window() {
            let on_resize = update.clone();
            listeners.push(EventListener::new(&window, "resize", move |_| on_resize()));
            let on_scroll = update.clone();
            listeners.push(EventListener::new_with_options(
                &window,
                "scroll",
                EventListenerOptions::run_in_capture_phase(),
                move |_| on_scroll(),
            ));
            if let Some(viewport) = window.visual_viewport() {
                for event in ["resize", "scroll"] {
                    let update = update.clone();
                    listeners.push(EventListener::new(&viewport, event, move |_| update()));
                }
            }
        }
        move || {
            if let Some(observer) = observer {
                observer.disconnect();
            }
            drop(resize);
            drop(listeners);
        }
    });
}

#[derive(Properties, PartialEq)]
pub struct TableColumnsPanelProps {
    pub spec: TablePanelSpec,
    pub on_close: Callback<()>,
}

#[component]
pub fn TableColumnsPanel(props: &TableColumnsPanelProps) -> Html {
    let services = use_service_context();
    let context = use_user_settings();
    let translate = use_translation();
    let draft = use_state(TableLayoutPreferencesDto::default);
    let draft_ref = use_mut_ref(TableLayoutPreferencesDto::default);
    let etag = use_state(|| None::<String>);
    let pending = use_state(|| false);
    let error = use_state(|| None::<Error>);
    let reset = use_state(|| false);
    let reset_ref = use_mut_ref(|| false);
    let draft_before_drag = use_mut_ref(|| None::<TableLayoutPreferencesDto>);
    let reset_before_drag = use_mut_ref(|| false);
    let conflict = use_state(|| None::<crate::services::TableLayoutSection>);
    let announcement = use_state(String::new);
    let panel_ref = use_node_ref();
    use_panel_anchor(panel_ref.clone(), props.spec.anchor.clone(), props.on_close.clone());
    let generation = services.auth.session_generation();
    let set_reset = {
        let reset = reset.clone();
        let reset_ref = reset_ref.clone();
        Callback::from(move |flag: bool| {
            *reset_ref.borrow_mut() = flag;
            reset.set(flag);
        })
    };
    let apply = {
        let draft = draft.clone();
        let draft_ref = draft_ref.clone();
        Callback::from(move |value: TableLayoutPreferencesDto| {
            *draft_ref.borrow_mut() = value.clone();
            draft.set(value);
        })
    };
    let reorder = {
        let on_drag_start = {
            let draft_before_drag = draft_before_drag.clone();
            let draft_ref = draft_ref.clone();
            let reset_before_drag = reset_before_drag.clone();
            let reset_ref = reset_ref.clone();
            Callback::from(move |()| {
                *draft_before_drag.borrow_mut() = Some(draft_ref.borrow().clone());
                *reset_before_drag.borrow_mut() = *reset_ref.borrow();
            })
        };
        let on_cancel = {
            let draft_before_drag = draft_before_drag.clone();
            let apply = apply.clone();
            let reset_before_drag = reset_before_drag.clone();
            let set_reset = set_reset.clone();
            Callback::from(move |()| {
                if let Some(snapshot) = draft_before_drag.borrow_mut().take() {
                    apply.emit(snapshot);
                }
                set_reset.emit(*reset_before_drag.borrow());
            })
        };
        let on_keyboard_move = {
            let columns = props.spec.columns.clone();
            let draft_ref = draft_ref.clone();
            let announcement = announcement.clone();
            let translate = translate.clone();
            Callback::from(move |(moved_id, _): (String, Vec<String>)| {
                let order = column_order(&columns, &draft_ref.borrow());
                if let Some(pos) = order.iter().position(|&idx| columns[idx].id.as_str() == moved_id) {
                    let label = columns[order[pos]].label.resolve(|key| translate.t(key));
                    announcement.set(
                        translate
                            .t("TABLE_COLUMNS.POSITION")
                            .replace("{column}", &label)
                            .replace("{position}", &(pos + 1).to_string())
                            .replace("{total}", &order.len().to_string()),
                    );
                }
            })
        };
        let on_reorder = {
            let draft_ref = draft_ref.clone();
            let apply = apply.clone();
            let set_reset = set_reset.clone();
            Callback::from(move |next_order: Vec<String>| {
                let next = with_column_order(&draft_ref.borrow(), next_order);
                apply.emit(next);
                set_reset.emit(false);
            })
        };
        use_pointer_reorder_with(
            Rc::new(draft.column_order.clone()),
            COLUMN_ID_ATTR,
            PointerReorderOptions {
                on_drag_start: Some(on_drag_start),
                on_cancel: Some(on_cancel),
                on_keyboard_move: Some(on_keyboard_move),
                ..Default::default()
            },
            on_reorder,
        )
    };
    {
        let services = services.clone();
        let spec = props.spec.clone();
        let context = context.clone();
        let apply = apply.clone();
        let etag = etag.clone();
        let error = error.clone();
        let pending = pending.clone();
        use_effect_with(props.spec.table_id.clone(), move |_| {
            if spec.supported {
                pending.set(true);
                yew::platform::spawn_local(async move {
                    let result = services.user_settings.table(spec.table_id.as_str()).await;
                    if services.auth.session_generation() != generation {
                        return;
                    }
                    match result {
                        Ok(section) => {
                            apply.emit(full_draft(&section.layout, &spec.columns));
                            etag.set(Some(section.etag.clone()));
                            if let Some(context) = context {
                                context.state.dispatch(UserSettingsAction::Section(
                                    generation,
                                    spec.table_id.to_string(),
                                    section,
                                ));
                            }
                        }
                        Err(err) => error.set(Some(err)),
                    }
                    pending.set(false);
                });
            }
            || ()
        });
    }
    let on_reset = {
        let reorder = reorder.clone();
        let draft_before_drag = draft_before_drag.clone();
        let apply = apply.clone();
        let set_reset = set_reset.clone();
        let columns = props.spec.columns.clone();
        Callback::from(move |_| {
            reorder.clear();
            *draft_before_drag.borrow_mut() = None;
            apply.emit(full_draft(&TableLayoutPreferencesDto::default(), &columns));
            set_reset.emit(true);
        })
    };
    let on_save = {
        let services = services.clone();
        let context = context.clone();
        let spec = props.spec.clone();
        let draft = draft.clone();
        let etag = etag.clone();
        let pending = pending.clone();
        let error = error.clone();
        let reset = reset.clone();
        let conflict = conflict.clone();
        let close = props.on_close.clone();
        Callback::from(move |_| {
            let Some(etag) = (*etag).clone() else {
                return;
            };
            let services = services.clone();
            let context = context.clone();
            let spec = spec.clone();
            let layout = (*draft).clone();
            let pending = pending.clone();
            let error = error.clone();
            let conflict = conflict.clone();
            let close = close.clone();
            let reset = *reset;
            pending.set(true);
            error.set(None);
            yew::platform::spawn_local(async move {
                let result = if reset {
                    services.user_settings.reset(spec.table_id.as_str(), &etag).await
                } else {
                    services.user_settings.save(spec.table_id.as_str(), layout, &etag).await
                };
                if services.auth.session_generation() != generation {
                    return;
                }
                match result {
                    Ok(section) => {
                        if let Some(context) = context {
                            context.state.dispatch(UserSettingsAction::Section(
                                generation,
                                spec.table_id.to_string(),
                                section,
                            ));
                        }
                        close.emit(());
                    }
                    Err(err) => {
                        if matches!(err, Error::PreconditionFailed(_)) {
                            if let Ok(section) = services.user_settings.table(spec.table_id.as_str()).await {
                                if services.auth.session_generation() == generation {
                                    conflict.set(Some(section));
                                }
                            }
                        }
                        error.set(Some(err));
                    }
                }
                pending.set(false);
            });
        })
    };
    let reapply = {
        let conflict = conflict.clone();
        let etag = etag.clone();
        let error = error.clone();
        Callback::from(move |_| {
            if let Some(section) = conflict.as_ref() {
                etag.set(Some(section.etag.clone()));
            }
            conflict.set(None);
            error.set(None);
        })
    };
    let close = {
        let on_close = props.on_close.clone();
        let pending = pending.clone();
        Callback::from(move |()| {
            if !*pending {
                on_close.emit(());
            }
        })
    };
    let dismiss = {
        let reorder = reorder.clone();
        let close = close.clone();
        Callback::from(move |()| {
            if !reorder.cancel() {
                close.emit(());
            }
        })
    };
    let hint_key = if context.as_ref().is_some_and(|context| context.state.settings.shared) {
        "TABLE_COLUMNS_SHARED"
    } else {
        "TABLE_COLUMNS"
    };
    let order = column_order(&props.spec.columns, &draft);
    let visible = visible_columns(&props.spec.columns, &draft);
    let entries = order.iter().map(|&index| {
        let column = &props.spec.columns[index];
        let id = column.id.to_string();
        let label = column.label.resolve(|key| translate.t(key));
        let checked = visible.contains(&index);
        let last_content = checked && column.content && visible.iter().filter(|i| props.spec.columns[**i].content).count() <= 1;
        let toggle = {
            let id = id.clone();
            let draft_ref = draft_ref.clone();
            let apply = apply.clone();
            let set_reset = set_reset.clone();
            Callback::from(move |checked: bool| {
                let mut value = draft_ref.borrow().clone();
                value.column_visibility.insert(id.clone(), checked);
                apply.emit(value);
                set_reset.emit(false);
            })
        };
        let handle_disabled = !column.can_reorder || *pending;
        let keydown = if handle_disabled { Callback::noop() } else { reorder.handle_keydown(&id) };
        let pointerdown = if handle_disabled { Callback::noop() } else { reorder.handle_pointerdown(&id) };
        let is_moving = reorder.dragging.as_deref() == Some(id.as_str());
        html! { <li key={column.id.as_str()} data-column-id={column.id.clone()} class={classes!("tp__table-columns__entry", is_moving.then_some("tp__table-columns__entry--moving"))}>
            <button type="button" class="tp__table-columns__handle tp__icon-button" disabled={handle_disabled}
                aria-label={translate.t("TABLE_COLUMNS.REORDER").replace("{column}", &label)} title={translate.t("TABLE_COLUMNS.KEYBOARD_HELP")}
                onkeydown={keydown} onpointerdown={pointerdown}>
                <AppIcon name="DragHandle"/>
            </button>
            <span class="tp__table-columns__label" title={label.clone()}>{label.clone()}
                if !column.can_hide { <small class="tp__table-columns__required">{translate.t("TABLE_COLUMNS.REQUIRED")}</small> }
            </span>
            if column.can_hide {
                <ToggleSwitch compact=true value={checked} readonly={last_content || *pending} aria_label={Some(label.to_string())} on_change={toggle}/>
            }
        </li> }
    }).collect::<Html>();
    let retry = {
        let services = services.clone();
        let spec = props.spec.clone();
        let apply = apply.clone();
        let etag = etag.clone();
        let error = error.clone();
        let pending = pending.clone();
        Callback::from(move |_| {
            let services = services.clone();
            let spec = spec.clone();
            let apply = apply.clone();
            let etag = etag.clone();
            let error = error.clone();
            let pending = pending.clone();
            pending.set(true);
            yew::platform::spawn_local(async move {
                let result = services.user_settings.table(spec.table_id.as_str()).await;
                if services.auth.session_generation() != generation {
                    return;
                }
                match result {
                    Ok(section) => {
                        apply.emit(full_draft(&section.layout, &spec.columns));
                        etag.set(Some(section.etag));
                        error.set(None);
                    }
                    Err(err) => error.set(Some(err)),
                }
                pending.set(false);
            });
        })
    };
    let error_text = error.as_ref().map(|err| match err {
        Error::PreconditionFailed(_) => translate.t("TABLE_COLUMNS.CONFLICT"),
        Error::BadRequest(code) | Error::Conflict(code) | Error::InternalServerError(code) => {
            let key = format!("TABLE_COLUMNS.ERROR_{}", code.trim_start_matches("settings_").to_uppercase());
            let text = translate.t(&key);
            if text == key {
                translate.t("TABLE_COLUMNS.ERROR")
            } else {
                text
            }
        }
        _ => translate.t("TABLE_COLUMNS.ERROR"),
    });
    let cancel_button = {
        let close = close.clone();
        Callback::from(move |_| close.emit(()))
    };
    let is_dragging = reorder.dragging.is_some();
    let content = html! { <CustomDialog node_ref={Some(panel_ref)} class={Some("tp__table-columns".to_owned())} open={true} modal={true} close_on_backdrop_click={true}
        on_close={Some(dismiss)} aria_label={Some(translate.t("TABLE_COLUMNS.TITLE"))}>
        <header><FieldLabel label={translate.t("TABLE_COLUMNS.TITLE")} field_id="TABLE_COLUMNS" hint_key={Some(hint_key.to_owned())}/></header>
        if props.spec.supported {
            if let Some(text) = error_text { <p role="alert">{text}</p> }
            <ul ref={reorder.list_ref} class={classes!("tp__table-columns__list", is_dragging.then_some("tp__table-columns__list--dragging"))} onpointermove={reorder.on_pointer_move} onpointerup={reorder.on_pointer_up}
                onpointercancel={reorder.on_pointer_cancel.clone()} onlostpointercapture={reorder.on_pointer_cancel}>{entries}</ul>
            <div aria-live="polite" class="tp__table-columns__live">{(*announcement).clone()}</div>
            <footer>
                if etag.is_none() && !*pending { <TextButton name="retry" icon="Refresh" title={translate.t("TABLE_COLUMNS.RETRY")} onclick={retry}/> }
                if conflict.is_some() { <TextButton name="reapply" class="tp__table-columns__reapply" onclick={reapply} title={translate.t("TABLE_COLUMNS.REAPPLY")}/> }
                <TextButton name="reset" class={classes!("tp__table-columns__reset", (*pending || etag.is_none()).then_some("disabled")).to_string()}
                    icon="Refresh" onclick={on_reset} disabled={*pending || etag.is_none()} title={translate.t("TABLE_COLUMNS.RESET")}/>
                <TextButton name="cancel" class={classes!("secondary", "tp__table-columns__cancel", (*pending).then_some("disabled")).to_string()}
                    icon="Cancel" onclick={cancel_button} disabled={*pending} title={translate.t("TABLE_COLUMNS.CANCEL")}/>
                <TextButton name="save" class={classes!("primary", "tp__table-columns__save", (*pending || etag.is_none() || conflict.is_some() || is_dragging).then_some("disabled")).to_string()}
                    icon="Save" onclick={on_save} disabled={*pending || etag.is_none() || conflict.is_some() || is_dragging} title={translate.t("TABLE_COLUMNS.SAVE")}/>
            </footer>
        } else { <p>{translate.t("TABLE_COLUMNS.LIMIT")}</p> }
    </CustomDialog> };
    crate::utils::in_body(content)
}

#[cfg(test)]
#[path = "columns_panel.test.rs"]
mod tests;

#[cfg(all(test, target_arch = "wasm32"))]
#[path = "columns_panel.browser.test.rs"]
mod browser_tests;
