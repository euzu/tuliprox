use gloo_timers::callback::Timeout;
use std::rc::Rc;
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{Element, IntersectionObserver};
use yew::prelude::*;

/// How long the picture must stay in view before it is requested. Cards that only fly past request nothing.
const SETTLE_MS: u32 = 150;
/// Failures after which the fallback stays until the picture comes into view again.
const MAX_FAILURES: u8 = 3;
/// Average wait before the second attempt, after the first failure.
const FIRST_RETRY_MS: u32 = 3_000;
/// Average wait before the third attempt, after the second failure.
const SECOND_RETRY_MS: u32 = 12_000;

/// Half to one and a half times the delay. Cards that a provider refused together must not come back together,
/// or it refuses them again. `random` is in `0.0..1.0`.
fn spread_delay_ms(delay: u32, random: f64) -> u32 { delay / 2 + (f64::from(delay) * random) as u32 }

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum LazyPictureEvent {
    Entered,
    Settled,
    Left,
    Loaded,
    Failed,
    RetryDue,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Settling,
    Loading,
    WaitingRetry,
    Loaded,
    GaveUp,
}

/// Pure load state of one picture url, without any DOM access.
///
/// Events carry the url they belong to. An event of an older url leaves this state unchanged,
/// so a late timer or load answer of a previous url cannot change the state of the current one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LazyPictureState {
    url: String,
    phase: Phase,
    failures: u8,
    in_view: bool,
}

impl LazyPictureState {
    pub(crate) fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), phase: Phase::Idle, failures: 0, in_view: false }
    }

    pub(crate) fn url(&self) -> &str { &self.url }

    /// Resets every part of the state when the url changes. The same url keeps its state.
    pub(crate) fn set_url(&mut self, url: &str) {
        if self.url != url {
            *self = Self::new(url.to_string());
        }
    }

    pub(crate) fn apply_event(&mut self, url: &str, event: LazyPictureEvent) {
        if self.url != url {
            return;
        }
        match event {
            LazyPictureEvent::Entered => {
                self.in_view = true;
                if self.phase == Phase::Idle {
                    self.phase = Phase::Settling;
                }
            }
            LazyPictureEvent::Settled => {
                if self.phase == Phase::Settling && self.in_view {
                    self.phase = Phase::Loading;
                }
            }
            LazyPictureEvent::Left => {
                self.in_view = false;
                // The failures stay counted, so a picture that is really missing costs one request per return.
                if self.phase != Phase::Loaded {
                    self.phase = Phase::Idle;
                }
            }
            LazyPictureEvent::Loaded => {
                if self.phase == Phase::Loading {
                    self.phase = Phase::Loaded;
                }
            }
            LazyPictureEvent::Failed => {
                if self.phase == Phase::Loading {
                    self.failures = self.failures.saturating_add(1);
                    self.phase = if self.failures >= MAX_FAILURES { Phase::GaveUp } else { Phase::WaitingRetry };
                }
            }
            LazyPictureEvent::RetryDue => {
                if self.phase == Phase::WaitingRetry && self.in_view {
                    self.phase = Phase::Loading;
                }
            }
        }
    }

    /// Whether the img element is rendered: a request is running, or the picture is loaded.
    pub(crate) fn shows_image(&self) -> bool { matches!(self.phase, Phase::Loading | Phase::Loaded) }

    pub(crate) fn is_loaded(&self) -> bool { self.phase == Phase::Loaded }

    pub(crate) fn is_settling(&self) -> bool { self.phase == Phase::Settling }

    #[cfg(test)]
    pub(crate) fn failures(&self) -> u8 { self.failures }

    /// Wait before the next attempt while a retry is due, or `None` when no retry is pending.
    pub(crate) fn retry_delay_ms(&self) -> Option<u32> {
        match (self.phase, self.failures) {
            (Phase::WaitingRetry, 1) => Some(FIRST_RETRY_MS),
            (Phase::WaitingRetry, 2) => Some(SECOND_RETRY_MS),
            _ => None,
        }
    }
}

pub(crate) enum LazyPictureAction {
    Show(String),
    Event { url: String, event: LazyPictureEvent },
}

/// The observer and the timers outlive a render, so they dispatch to the current state instead of a captured one.
impl Reducible for LazyPictureState {
    type Action = LazyPictureAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        let mut next = (*self).clone();
        match action {
            LazyPictureAction::Show(url) => next.set_url(&url),
            LazyPictureAction::Event { url, event } => next.apply_event(&url, event),
        }
        Rc::new(next)
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct LazyPictureProps {
    pub url: String,
    pub fallback: Html,
}

type PictureDispatcher = UseReducerDispatcher<LazyPictureState>;

fn send(picture: &PictureDispatcher, url: &str, event: LazyPictureEvent) {
    picture.dispatch(LazyPictureAction::Event { url: url.to_string(), event });
}

fn request_at_once(picture: &PictureDispatcher, url: &str) {
    send(picture, url, LazyPictureEvent::Entered);
    send(picture, url, LazyPictureEvent::Settled);
}

/// One call can carry several changes of the picture, oldest first. Only the last one tells where it is now.
fn is_in_view(entries: &JsValue) -> bool {
    let Some(entries) = entries.dyn_ref::<js_sys::Array>() else {
        return false;
    };
    let Some(last) = entries.length().checked_sub(1).map(|index| entries.get(index)) else {
        return false;
    };
    js_sys::Reflect::get(&last, &JsValue::from("isIntersecting"))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// A picture that is requested only while its place is in view, and retried on failure.
///
/// The observed element is the invisible overlay in the poster box, so it is present in every
/// state and the observer does not depend on whether the img is already rendered. Leaving the
/// view before the picture loaded removes the img, which cancels the request in the browser.
#[component]
pub(super) fn LazyPicture(props: &LazyPictureProps) -> Html {
    let picture = use_reducer_eq(|| LazyPictureState::new(props.url.clone()));
    let node_ref = use_node_ref();
    let url = props.url.clone();

    // Declared first: a new url resets the stored state before the observer of the new url is created.
    {
        let picture = picture.dispatcher();
        use_effect_with(url.clone(), move |url| {
            picture.dispatch(LazyPictureAction::Show(url.clone()));
            || ()
        });
    }

    // Until the reset effect runs, a stale state must not render the old picture under the new url.
    let state = if picture.url() == url { (*picture).clone() } else { LazyPictureState::new(url.clone()) };
    let loaded = state.is_loaded();

    {
        let node_ref = node_ref.clone();
        let picture = picture.dispatcher();
        use_effect_with((url.clone(), loaded), move |(url, loaded)| {
            if *loaded {
                // A loaded picture stays as it is, also outside the view.
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let Some(element) = node_ref.cast::<Element>() else {
                // Without an element there is no view to wait for. Request the picture at once.
                request_at_once(&picture, url);
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            };
            let picture_cb = picture.clone();
            let url_cb = url.clone();
            let closure = Closure::wrap(Box::new(move |entries: JsValue, _: JsValue| {
                let event = if is_in_view(&entries) { LazyPictureEvent::Entered } else { LazyPictureEvent::Left };
                send(&picture_cb, &url_cb, event);
            }) as Box<dyn FnMut(JsValue, JsValue)>);
            if let Ok(observer) = IntersectionObserver::new(closure.as_ref().unchecked_ref()) {
                observer.observe(&element);
                Box::new(move || {
                    observer.disconnect();
                    drop(closure);
                }) as Box<dyn FnOnce()>
            } else {
                // Without IntersectionObserver support the picture is requested at once.
                request_at_once(&picture, url);
                Box::new(move || drop(closure)) as Box<dyn FnOnce()>
            }
        });
    }

    {
        let picture = picture.dispatcher();
        let settling = state.is_settling();
        use_effect_with((url.clone(), settling), move |(url, settling)| {
            if !*settling {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            }
            let picture = picture.clone();
            let timer_url = url.clone();
            let timer = Timeout::new(SETTLE_MS, move || {
                send(&picture, &timer_url, LazyPictureEvent::Settled);
            });
            Box::new(move || drop(timer)) as Box<dyn FnOnce()>
        });
    }

    {
        let picture = picture.dispatcher();
        let retry_delay = state.retry_delay_ms();
        use_effect_with((url.clone(), retry_delay), move |(url, retry_delay)| {
            let Some(delay) = *retry_delay else {
                return Box::new(|| ()) as Box<dyn FnOnce()>;
            };
            let picture = picture.clone();
            let timer_url = url.clone();
            let timer = Timeout::new(spread_delay_ms(delay, js_sys::Math::random()), move || {
                send(&picture, &timer_url, LazyPictureEvent::RetryDue);
            });
            Box::new(move || drop(timer)) as Box<dyn FnOnce()>
        });
    }

    let onload = {
        let picture = picture.dispatcher();
        let url = url.clone();
        Callback::from(move |_: Event| send(&picture, &url, LazyPictureEvent::Loaded))
    };
    let onerror = {
        let picture = picture.dispatcher();
        let url = url.clone();
        Callback::from(move |_: Event| send(&picture, &url, LazyPictureEvent::Failed))
    };

    html! {
        <>
            if state.shows_image() {
                <img src={url.clone()} alt="" decoding="async" {onload} {onerror} />
            } else {
                { props.fallback.clone() }
            }
            <div ref={node_ref} aria-hidden="true" style="position:absolute;inset:0;pointer-events:none;" />
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://img.example/poster.png";
    const OTHER_URL: &str = "https://img.example/other.png";

    fn entered(state: &mut LazyPictureState) { state.apply_event(URL, LazyPictureEvent::Entered); }

    fn settling_state() -> LazyPictureState {
        let mut state = LazyPictureState::new(URL);
        entered(&mut state);
        state
    }

    fn loading_state() -> LazyPictureState {
        let mut state = settling_state();
        state.apply_event(URL, LazyPictureEvent::Settled);
        state
    }

    #[test]
    fn picture_is_requested_only_after_entered_and_settled() {
        let mut state = LazyPictureState::new(URL);
        assert!(!state.shows_image());
        assert_eq!(state.failures(), 0);

        entered(&mut state);
        assert!(!state.shows_image(), "entered alone must not request the picture");
        assert!(state.is_settling());

        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(state.shows_image());
        assert!(!state.is_loaded());
    }

    #[test]
    fn card_that_only_flies_past_requests_nothing() {
        let mut state = settling_state();
        state.apply_event(URL, LazyPictureEvent::Left);
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(!state.shows_image());
        assert_eq!(state.failures(), 0);
    }

    #[test]
    fn leaving_before_loaded_removes_the_picture_and_restarts_on_return() {
        let mut state = loading_state();
        assert!(state.shows_image());

        state.apply_event(URL, LazyPictureEvent::Left);
        assert!(!state.shows_image(), "the img element is removed so the browser cancels the request");

        state.apply_event(URL, LazyPictureEvent::Loaded);
        assert!(!state.shows_image(), "a late load answer of the removed request is ignored");

        entered(&mut state);
        assert!(!state.shows_image(), "the restart waits for the settle time again");
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(state.shows_image());
        assert_eq!(state.failures(), 0, "leaving is not a failure");
    }

    #[test]
    fn loaded_picture_stays_outside_the_view() {
        let mut state = loading_state();
        state.apply_event(URL, LazyPictureEvent::Loaded);
        assert!(state.is_loaded());

        state.apply_event(URL, LazyPictureEvent::Left);
        assert!(state.shows_image());
        assert!(state.is_loaded());
    }

    #[test]
    fn failures_retry_after_three_and_twelve_seconds_then_wait_for_a_return() {
        let mut state = loading_state();

        state.apply_event(URL, LazyPictureEvent::Failed);
        assert!(!state.shows_image(), "the fallback is shown while waiting for the retry");
        assert_eq!(state.failures(), 1);
        assert_eq!(state.retry_delay_ms(), Some(3_000));

        state.apply_event(URL, LazyPictureEvent::RetryDue);
        assert!(state.shows_image());

        state.apply_event(URL, LazyPictureEvent::Failed);
        assert_eq!(state.failures(), 2);
        assert_eq!(state.retry_delay_ms(), Some(12_000));

        state.apply_event(URL, LazyPictureEvent::RetryDue);
        assert!(state.shows_image());

        state.apply_event(URL, LazyPictureEvent::Failed);
        assert!(!state.shows_image());
        assert_eq!(state.failures(), 3);
        assert_eq!(state.retry_delay_ms(), None);

        state.apply_event(URL, LazyPictureEvent::RetryDue);
        entered(&mut state);
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(!state.shows_image(), "after the third failure the fallback stays while in view");

        state.apply_event(URL, LazyPictureEvent::Left);
        entered(&mut state);
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(state.shows_image(), "coming back into view allows one more attempt");
        state.apply_event(URL, LazyPictureEvent::Failed);
        assert!(!state.shows_image());
        assert_eq!(state.retry_delay_ms(), None);
    }

    #[test]
    fn retry_due_outside_the_view_starts_nothing_until_return() {
        let mut state = loading_state();
        state.apply_event(URL, LazyPictureEvent::Failed);
        assert_eq!(state.retry_delay_ms(), Some(3_000));

        state.apply_event(URL, LazyPictureEvent::Left);
        state.apply_event(URL, LazyPictureEvent::RetryDue);
        assert!(!state.shows_image(), "no retry while the element is out of view");
        assert_eq!(state.failures(), 1);

        entered(&mut state);
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(state.shows_image(), "the picture starts again when the element comes back");
    }

    #[test]
    fn retries_are_spread_around_the_delay() {
        assert_eq!(spread_delay_ms(FIRST_RETRY_MS, 0.0), 1_500);
        assert_eq!(spread_delay_ms(FIRST_RETRY_MS, 0.5), 3_000);
        assert_eq!(spread_delay_ms(SECOND_RETRY_MS, 0.999), 17_988);
    }

    #[test]
    fn events_without_a_request_are_ignored() {
        let mut state = LazyPictureState::new(URL);
        for event in [
            LazyPictureEvent::Settled,
            LazyPictureEvent::Loaded,
            LazyPictureEvent::Failed,
            LazyPictureEvent::RetryDue,
            LazyPictureEvent::Left,
        ] {
            state.apply_event(URL, event);
        }
        assert!(!state.shows_image());
        assert_eq!(state.failures(), 0);
        assert_eq!(state.retry_delay_ms(), None);
    }

    #[test]
    fn loaded_after_a_retry_keeps_the_picture() {
        let mut state = loading_state();
        state.apply_event(URL, LazyPictureEvent::Failed);
        state.apply_event(URL, LazyPictureEvent::RetryDue);
        state.apply_event(URL, LazyPictureEvent::Loaded);
        assert!(state.is_loaded());
        assert_eq!(state.failures(), 1);
    }

    #[test]
    fn new_url_resets_everything_and_old_events_are_ignored() {
        let mut state = loading_state();
        for _ in 0..3 {
            state.apply_event(URL, LazyPictureEvent::Failed);
            state.apply_event(URL, LazyPictureEvent::RetryDue);
        }
        assert_eq!(state.failures(), 3);
        assert!(!state.shows_image());

        state.set_url(OTHER_URL);
        assert_eq!(state.url(), OTHER_URL);
        assert!(!state.shows_image());
        assert_eq!(state.failures(), 0);
        assert_eq!(state.retry_delay_ms(), None);

        state.apply_event(OTHER_URL, LazyPictureEvent::Entered);
        state.apply_event(URL, LazyPictureEvent::Settled);
        assert!(!state.shows_image(), "a settle timer of the old url must not start the new picture");

        state.apply_event(OTHER_URL, LazyPictureEvent::Settled);
        assert!(state.shows_image());

        state.apply_event(URL, LazyPictureEvent::Failed);
        assert!(state.shows_image(), "a failure of the old url must not change the new picture");
        assert_eq!(state.failures(), 0);

        state.apply_event(URL, LazyPictureEvent::Loaded);
        assert!(!state.is_loaded(), "a load answer of the old url must not mark the new picture loaded");
    }

    #[test]
    fn same_url_keeps_its_state() {
        let mut state = loading_state();
        state.set_url(URL);
        assert!(state.shows_image());
        state.apply_event(URL, LazyPictureEvent::Loaded);
        state.set_url(URL);
        assert!(state.is_loaded());
    }
}
