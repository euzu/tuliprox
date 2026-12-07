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

/// Orders the answers of overlapping reloads of one view.
///
/// Every reload is numbered when it starts. An answer is shown unless the answer to a newer
/// reload was shown already, so a slow answer still lands while newer reloads are in flight,
/// and an old answer (success or failure) never replaces a newer one. Dropping every answer
/// but the latest one would starve the view while events keep arriving faster than a fetch.
#[derive(Debug, Default)]
pub struct ReloadOrder {
    /// Number of the newest reload started.
    issued: u64,
    /// Number of the newest reload whose answer was shown; `0` before the first.
    applied: u64,
}

impl ReloadOrder {
    /// Numbers a reload that is about to start.
    pub fn issue(&mut self) -> u64 {
        self.issued = self.issued.saturating_add(1);
        self.issued
    }

    /// Whether the answer to reload `generation` may be shown; records it as shown if so.
    pub fn accept(&mut self, generation: u64) -> bool {
        if generation <= self.applied {
            return false;
        }
        self.applied = generation;
        true
    }
}

/// Calls `reload` once on mount, after every burst of job events for `lane` (or any lane),
/// when the socket reconnects, and every few seconds while the tab is visible.
///
/// The views re-read the server's snapshot instead of patching state from events, so a
/// missed or reordered event can never leave them wrong for longer than one poll. Views
/// order the answers with [`ReloadOrder`] so overlapping reloads keep that promise.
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

/// How often an idle page refreshes its clock: enough for "failed in the last 24 h" and the
/// day a history time is shown under to stay right on a page left open.
const IDLE_TICK_MS: u32 = 30_000;

/// The current time in Unix milliseconds. Ticks every second while `ticking`, so running and
/// waiting times move between reloads, and slowly otherwise, so an idle page does not go stale.
#[hook]
pub fn use_ticking_now_ms(ticking: bool) -> i64 {
    let now = use_state(now_ms);
    {
        let now = now.clone();
        use_effect_with(ticking, move |&ticking| {
            now.set(now_ms());
            let interval = Interval::new(if ticking { 1_000 } else { IDLE_TICK_MS }, move || now.set(now_ms()));
            move || drop(interval)
        });
    }
    *now
}

/// The browser clock in Unix milliseconds.
#[allow(clippy::cast_possible_truncation)]
pub fn now_ms() -> i64 { js_sys::Date::now() as i64 }

#[cfg(test)]
mod tests {
    use super::ReloadOrder;

    #[test]
    fn a_slow_answer_still_lands_while_newer_reloads_are_in_flight() {
        let mut order = ReloadOrder::default();
        let first = order.issue();
        let second = order.issue();
        let third = order.issue();
        assert!(order.accept(first));
        assert!(order.accept(third));
        assert!(!order.accept(second));
    }

    #[test]
    fn an_old_answer_never_replaces_a_newer_one() {
        let mut order = ReloadOrder::default();
        let old = order.issue();
        let new = order.issue();
        assert!(order.accept(new));
        assert!(!order.accept(old));
        assert!(!order.accept(new));
        let next = order.issue();
        assert!(order.accept(next));
    }
}
