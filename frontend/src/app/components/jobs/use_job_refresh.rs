//! Keeps a job view fresh: re-reads on job events, coalescing bursts, and polls slowly while visible.

use crate::{hooks::use_service_context, model::EventMessage};
use gloo_timers::callback::{Interval, Timeout};
use yew::prelude::*;

/// Job events arriving within this window cause one reload, not one each.
const EVENT_COALESCE_MS: u32 = 300;
/// Slow poll so wait and run times and expiry stay fresh without any event.
const POLL_INTERVAL_MS: u32 = 10_000;

/// Whether the browser tab is hidden; polling then pauses until the next event or poll.
fn document_hidden() -> bool { web_sys::window().and_then(|window| window.document()).is_some_and(|doc| doc.hidden()) }

/// Whether a job event concerns the watched lane (`None` watches every lane).
pub fn event_concerns_lane(message: &EventMessage, lane: Option<&str>) -> bool {
    match message {
        EventMessage::JobChanged(event) => lane.is_none_or(|lane| event.job.lane == lane),
        _ => false,
    }
}

/// Calls `reload` once on mount, after every burst of job events for `lane` (or any lane),
/// when the socket reconnects, and every few seconds while the tab is visible.
///
/// The views re-read the server's snapshot instead of patching state from events, so a
/// missed or reordered event can never leave them wrong for longer than one poll.
#[hook]
pub fn use_job_refresh(lane: Option<&'static str>, enabled: bool, reload: Callback<()>) {
    let services = use_service_context();
    let pending = use_mut_ref(|| false);
    let coalesce_timer = use_mut_ref(|| None::<Timeout>);

    use_effect_with(enabled, move |&enabled| {
        let mut subscription = None;
        let mut poll = None;
        if enabled {
            reload.emit(());

            let schedule = {
                let reload = reload.clone();
                let pending = pending.clone();
                let coalesce_timer = coalesce_timer.clone();
                move || {
                    if std::mem::replace(&mut *pending.borrow_mut(), true) {
                        return;
                    }
                    let reload = reload.clone();
                    let pending = pending.clone();
                    // Replacing the slot drops the previous timer, which has already fired.
                    *coalesce_timer.borrow_mut() = Some(Timeout::new(EVENT_COALESCE_MS, move || {
                        *pending.borrow_mut() = false;
                        reload.emit(());
                    }));
                }
            };

            let reload_on_reconnect = reload.clone();
            subscription = Some(services.event.subscribe(move |message| {
                if let EventMessage::WebSocketStatus(true) = message {
                    reload_on_reconnect.emit(());
                } else if event_concerns_lane(&message, lane) {
                    schedule();
                }
            }));

            let reload = reload.clone();
            poll = Some(Interval::new(POLL_INTERVAL_MS, move || {
                if !document_hidden() {
                    reload.emit(());
                }
            }));
        }
        move || {
            drop(poll);
            coalesce_timer.borrow_mut().take();
            *pending.borrow_mut() = false;
            if let Some(subscription) = subscription {
                services.event.unsubscribe(subscription);
            }
        }
    });
}

/// The current time in Unix milliseconds, ticking every second while `ticking`, so running
/// and waiting times move between reloads.
#[hook]
pub fn use_ticking_now_ms(ticking: bool) -> i64 {
    let now = use_state(now_ms);
    {
        let now = now.clone();
        use_effect_with(ticking, move |&ticking| {
            now.set(now_ms());
            let interval = ticking.then(|| Interval::new(1_000, move || now.set(now_ms())));
            move || drop(interval)
        });
    }
    *now
}

/// The browser clock in Unix milliseconds.
#[allow(clippy::cast_possible_truncation)]
pub fn now_ms() -> i64 { js_sys::Date::now() as i64 }
