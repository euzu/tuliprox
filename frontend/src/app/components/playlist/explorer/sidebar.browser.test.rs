use super::*;
use crate::{
    hooks::ServiceContext, i18n::I18nProvider, model::WebConfig, provider::IconContextProvider, services::FlagsService,
};
use gloo_timers::future::TimeoutFuture;
use shared::model::UiPlaylistItem;
use std::{collections::HashMap, rc::Rc, sync::Arc};
use wasm_bindgen::{prelude::*, JsValue};
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use web_sys::{Element, HtmlElement};
wasm_bindgen_test_configure!(run_in_browser);

#[wasm_bindgen(inline_js = r#"
let originalFetch;
let originalFrame;
let frames;
export function startSidebarReorderMock() {
  originalFrame = window.requestAnimationFrame;
  frames = 0;
  window.requestAnimationFrame = callback => {
    frames++;
    return originalFrame.call(window, callback);
  };
  originalFetch = window.fetch;
  window.fetch = async function(request) {
    const url = typeof request === 'string' ? request : request.url;
    if (url.includes('/group_order')) {
      return new Response(JSON.stringify({groups: []}), {
        status: 200,
        headers: {'Content-Type': 'application/json'}
      });
    }
    return new Response('{}', {status: 200, headers: {'Content-Type': 'application/json'}});
  };
}
export function stopSidebarReorderMock() {
  window.fetch = originalFetch;
  window.requestAnimationFrame = originalFrame;
}
export function sidebarDragFrames() {
  return frames;
}
export function sendSidebarKey(node, key) {
  node.dispatchEvent(new KeyboardEvent('keydown', {key, bubbles: true, cancelable: true}));
}
export function sendSidebarKeyToActive(key) {
  (document.activeElement ?? document.body).dispatchEvent(new KeyboardEvent('keydown', {key, bubbles: true, cancelable: true}));
}
export function sendSidebarPointer(node, type, y, pointerId = 13) {
  node.dispatchEvent(new PointerEvent(type, {
    pointerId,
    pointerType: 'touch',
    isPrimary: true,
    button: 0,
    clientY: y,
    bubbles: true,
    cancelable: true
  }));
}
"#)]
extern "C" {
    #[wasm_bindgen(js_name = startSidebarReorderMock)]
    fn start_mock();
    #[wasm_bindgen(js_name = stopSidebarReorderMock)]
    fn stop_mock();
    #[wasm_bindgen(js_name = sidebarDragFrames)]
    fn frames() -> u32;
    #[wasm_bindgen(js_name = sendSidebarKeyToActive)]
    fn key_to_active(key: &str);
    #[wasm_bindgen(js_name = sendSidebarPointer)]
    fn pointer(node: &Element, kind: &str, y: f64);
    #[wasm_bindgen(js_name = sendSidebarPointer)]
    fn pointer_with_id(node: &Element, kind: &str, y: f64, pointer_id: i32);
}

struct MockGuard;
impl Drop for MockGuard {
    fn drop(&mut self) { stop_mock(); }
}

fn make_group(title: &str) -> Rc<UiPlaylistGroup> {
    let channel = Rc::new(UiPlaylistItem {
        virtual_id: 1,
        group: Arc::from(title),
        title: Arc::from(format!("{title} 1")),
        ..Default::default()
    });
    Rc::new(UiPlaylistGroup {
        id: 1,
        title: Arc::from(title),
        channels: vec![channel],
        xtream_cluster: XtreamCluster::Live,
    })
}

#[component]
fn Harness() -> Html {
    let services = use_state(|| ServiceContext::new(&WebConfig::default(), FlagsService::new()));
    let groups = Rc::new(vec![make_group("A"), make_group("B"), make_group("C")]);
    let translations = HashMap::from([("en".to_owned(), serde_json::json!({}))]);
    let generation = CatalogGeneration {
        source_revision: 1,
        catalog_revision: 1,
        target_name: Some("main".to_owned()),
        cluster: XtreamCluster::Live,
    };

    html! {
        <I18nProvider translations={translations}>
            <IconContextProvider icons={vec![]}>
                <ContextProvider<UseStateHandle<ServiceContext>> context={services}>
                    <style>
                        {".side { height: 300px; overflow-y: auto; display: flex; flex-direction: column; } \
                          .tp__explorer-reorder-list { display: flex; flex-direction: column; } \
                          .tp__explorer-reorder-row { height: 40px; box-sizing: border-box; display: flex; align-items: center; } \
                          .tp__explorer-drag-handle { display: inline-flex; width: 20px; height: 20px; }"}
                    </style>
                    <ExplorerSidebar
                        cluster={XtreamCluster::Live}
                        groups={Some(Id::new(Rc::clone(&groups)))}
                        all_cluster_groups={Some(Id::new(groups))}
                        target_name={Some("main".to_owned())}
                        generation={generation}
                        can_reorder={true}
                        total_items={3}
                        edited_count={0}
                        without_epg_count={0}
                        selected_group={SelectedGroup::All}
                        on_select_group={Callback::noop()}
                    />
                </ContextProvider<UseStateHandle<ServiceContext>>>
            </IconContextProvider>
        </I18nProvider>
    }
}

async fn settle() {
    TimeoutFuture::new(0).await;
    TimeoutFuture::new(0).await;
}

fn find(selector: &str) -> Result<Element, JsValue> {
    gloo_utils::document().query_selector(selector)?.ok_or_else(|| JsValue::from_str(selector))
}

fn click(selector: &str) -> Result<(), JsValue> {
    find(selector)?.dispatch_event(&web_sys::Event::new("click")?)?;
    Ok(())
}

fn order() -> Result<Vec<String>, JsValue> {
    let rows = find(".tp__explorer-reorder-list")?.query_selector_all("[data-group-title]")?;
    Ok((0..rows.length())
        .filter_map(|i| rows.item(i)?.dyn_into::<Element>().ok()?.get_attribute("data-group-title"))
        .collect())
}

async fn wait_for_reorder(original: &[&str]) -> Result<Vec<String>, JsValue> {
    for _ in 0..50 {
        let current = order()?;
        if current.iter().map(String::as_str).ne(original.iter().copied()) {
            return Ok(current);
        }
        TimeoutFuture::new(16).await;
    }
    order()
}

#[wasm_bindgen_test(async)]
async fn explorer_sidebar_pointer_reorder_follows_cursor_and_restores_on_cancel_or_escape() -> Result<(), JsValue> {
    start_mock();
    let _mock = MockGuard;

    let root = gloo_utils::document().create_element("div")?;
    gloo_utils::document().body().ok_or_else(|| JsValue::from_str("missing body"))?.append_child(&root)?;
    let handle = yew::Renderer::<Harness>::with_root(root.clone()).render();
    settle().await;

    click(".tp__explorer-side-header button.tp__text-button")?;
    settle().await;
    for _ in 0..50 {
        if gloo_utils::document().query_selector(".tp__explorer-drag-handle[tabindex='-1']")?.is_some() {
            break;
        }
        TimeoutFuture::new(16).await;
    }
    assert!(gloo_utils::document().query_selector(".tp__explorer-drag-handle[tabindex='-1']")?.is_some());
    assert_eq!(order()?, vec!["A", "B", "C"]);
    assert_eq!(frames(), 0, "entering reorder mode must not schedule animation frames");

    // 1. Small move below 5 px stays idle; moving below C's midpoint reorders live and tracks cursor.
    let list = find(".tp__explorer-reorder-list")?;
    let row_a = find("div[data-group-title='A']")?.dyn_into::<HtmlElement>()?;
    let handle_a = find("div[data-group-title='A'] .tp__explorer-drag-handle")?;
    let start_a = handle_a.get_bounding_client_rect().top();

    pointer(&handle_a, "pointerdown", start_a);
    settle().await;
    pointer(&list, "pointermove", start_a + 3.0);
    TimeoutFuture::new(40).await;
    assert_eq!(order()?, vec!["A", "B", "C"]);
    assert!(row_a.style().get_property_value("transform")?.is_empty());
    assert_eq!(frames(), 0, "movement below 5 px must not start the animation loop");

    let row_c_bounds = find("div[data-group-title='C']")?.get_bounding_client_rect();
    let below_c_mid = row_c_bounds.top() + row_c_bounds.height() / 2.0 + 5.0;
    pointer(&list, "pointermove", below_c_mid);
    let reordered = wait_for_reorder(&["A", "B", "C"]).await?;
    TimeoutFuture::new(40).await;
    assert_eq!(reordered, vec!["B", "C", "A"]);
    assert_eq!(order()?, vec!["B", "C", "A"]);
    assert!(row_a.class_list().contains("tp__explorer-reorder-row--moving"));
    assert!(!row_a.style().get_property_value("transform")?.is_empty());

    // 2. Pointer up commits the draft order and clears moving visuals + animation loop.
    pointer(&list, "pointerup", below_c_mid);
    settle().await;
    assert_eq!(order()?, vec!["B", "C", "A"]);
    assert!(!row_a.class_list().contains("tp__explorer-reorder-row--moving"));
    assert!(row_a.style().get_property_value("transform")?.is_empty());
    let stopped_frames = frames();
    TimeoutFuture::new(40).await;
    assert_eq!(frames(), stopped_frames, "pointerup must stop the animation loop");

    // 3. Second drag of B downward, then pointercancel restores ["B", "C", "A"].
    let row_b = find("div[data-group-title='B']")?.dyn_into::<HtmlElement>()?;
    let handle_b = find("div[data-group-title='B'] .tp__explorer-drag-handle")?;
    let start_b = handle_b.get_bounding_client_rect().top();
    let row_a_bounds = find("div[data-group-title='A']")?.get_bounding_client_rect();
    let below_a_mid = row_a_bounds.top() + row_a_bounds.height() / 2.0 + 5.0;

    pointer(&handle_b, "pointerdown", start_b);
    settle().await;
    pointer(&list, "pointermove", below_a_mid);
    assert_eq!(wait_for_reorder(&["B", "C", "A"]).await?, vec!["C", "A", "B"]);
    // A cancel or lost capture of another pointer must not end this drag.
    pointer_with_id(&list, "pointercancel", below_a_mid, 99);
    pointer_with_id(&list, "lostpointercapture", below_a_mid, 99);
    settle().await;
    assert_eq!(order()?, vec!["C", "A", "B"]);
    assert!(row_b.class_list().contains("tp__explorer-reorder-row--moving"));
    pointer(&list, "pointercancel", below_a_mid);
    settle().await;
    assert_eq!(order()?, vec!["B", "C", "A"]);
    assert!(!row_b.class_list().contains("tp__explorer-reorder-row--moving"));
    assert!(row_b.style().get_property_value("transform")?.is_empty());

    // 4. Drag B downward, then Escape restores ["B", "C", "A"] even after the handle lost focus.
    let start_b = handle_b.get_bounding_client_rect().top();
    let row_a_bounds = find("div[data-group-title='A']")?.get_bounding_client_rect();
    let below_a_mid = row_a_bounds.top() + row_a_bounds.height() / 2.0 + 5.0;

    pointer(&handle_b, "pointerdown", start_b);
    settle().await;
    pointer(&list, "pointermove", below_a_mid);
    assert_eq!(wait_for_reorder(&["B", "C", "A"]).await?, vec!["C", "A", "B"]);
    if let Some(focused) = handle_b.dyn_ref::<HtmlElement>() {
        focused.blur()?;
    }
    let active = gloo_utils::document().active_element();
    assert!(active.as_ref() != Some(&handle_b), "the handle must not hold focus for this check");
    key_to_active("Escape");
    settle().await;
    assert_eq!(order()?, vec!["B", "C", "A"]);
    assert!(!row_b.class_list().contains("tp__explorer-reorder-row--moving"));
    assert!(row_b.style().get_property_value("transform")?.is_empty());
    assert!(!list.class_list().contains("tp__explorer-reorder-list--dragging"));

    handle.destroy();
    root.remove();
    Ok(())
}
