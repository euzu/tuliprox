use shared::model::WebPlayerClientDto;
use wasm_bindgen::prelude::*;
use web_sys::Element;

#[wasm_bindgen(module = "/src/app/components/web_player/media.js")]
extern "C" {
    type Handle;
    #[wasm_bindgen(method)]
    fn detach(this: &Handle);

    fn capabilities() -> String;
    fn attach(video: &Element, url: &str, is_hls: bool, library: &str, on_failure: &Closure<dyn FnMut()>) -> Handle;
    #[wasm_bindgen(js_name = onLeave)]
    fn on_leave(callback: &Closure<dyn FnMut()>) -> Handle;
    #[wasm_bindgen(js_name = stopOnLeave)]
    pub fn stop_on_leave(url: &str, token: Option<String>);
}

/// What this browser plays.
pub fn client() -> WebPlayerClientDto { serde_json::from_str(&capabilities()).unwrap_or_default() }

/// A JavaScript object together with the callback it calls; dropping it ends both.
pub struct Attached {
    handle: Handle,
    _callback: Closure<dyn FnMut()>,
}

impl Attached {
    pub fn title(video: &Element, url: &str, is_hls: bool, library: &str, on_failure: impl FnMut() + 'static) -> Self {
        let callback = Closure::<dyn FnMut()>::new(on_failure);
        Self { handle: attach(video, url, is_hls, library, &callback), _callback: callback }
    }

    pub fn page_leave(on_leave_page: impl FnMut() + 'static) -> Self {
        let callback = Closure::<dyn FnMut()>::new(on_leave_page);
        Self { handle: on_leave(&callback), _callback: callback }
    }
}

impl Drop for Attached {
    fn drop(&mut self) { self.handle.detach(); }
}
