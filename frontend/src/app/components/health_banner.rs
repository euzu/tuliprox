use crate::{
    app::context::{ConfigContext, StatusContext},
    hooks::use_websocket_status,
    i18n::use_translation,
    model::ViewType,
    utils::set_location_hash,
};
use gloo_timers::callback::{Interval, Timeout};
use std::{cell::RefCell, rc::Rc};

mod popover;
use popover::{HealthPopover, DETAILS_ID};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use yew::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Health {
    Unknown,
    Healthy,
    Degraded,
    Unhealthy,
}

impl Health {
    fn modifier(self) -> &'static str {
        match self {
            Health::Unknown => "tp__health-banner--unknown",
            Health::Healthy => "tp__health-banner--healthy",
            Health::Degraded => "tp__health-banner--degraded",
            Health::Unhealthy => "tp__health-banner--unhealthy",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signal {
    Ok,
    Warn,
    Bad,
}

impl Signal {
    fn modifier(self) -> &'static str {
        match self {
            Signal::Ok => "tp__health-banner__signal--ok",
            Signal::Warn => "tp__health-banner__signal--warn",
            Signal::Bad => "tp__health-banner__signal--bad",
        }
    }
}

// A provider is considered "near capacity" (amber) at or above this usage ratio.
const CAPACITY_WARN_RATIO: f64 = 0.8;

struct ProviderRow {
    name: Arc<str>,
    current: usize,
    /// `None` when the account is not in the capacity lookup (its limit is unknown), `Some(0)` when unlimited.
    max: Option<u16>,
    signal: Signal,
}

/// One input's pool: its accounts are judged together, so one saturated alias with free capacity
/// elsewhere in the pool does not raise a warning.
struct ProviderGroupRow {
    name: Arc<str>,
    current: usize,
    /// Pool limit: `None` when a member limit is unknown, `Some(0)` when unlimited.
    max: Option<u32>,
    signal: Signal,
    /// The active accounts of a pool; empty when the pool row already shows the only member.
    members: Vec<ProviderRow>,
}

/// Groups the active account rows by pool. The capacity of a pool sums every enabled member, including
/// idle ones, so the pool's share reflects what it can carry.
fn group_provider_rows(
    provider_rows: &[ProviderRow],
    capacity_lookup: &HashMap<Arc<str>, u16>,
    group_lookup: &HashMap<Arc<str>, Arc<str>>,
) -> Vec<ProviderGroupRow> {
    let group_of = |name: &Arc<str>| group_lookup.get(name).cloned().unwrap_or_else(|| name.clone());
    let mut keys: Vec<Arc<str>> = Vec::new();
    for row in provider_rows {
        let key = group_of(&row.name);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    keys.into_iter()
        .map(|key| {
            let members: Vec<&ProviderRow> = provider_rows.iter().filter(|row| group_of(&row.name) == key).collect();
            let lookup_limits: Vec<u16> =
                capacity_lookup.iter().filter(|(name, _)| group_of(name) == key).map(|(_, max)| *max).collect();
            let uses_lookup = !lookup_limits.is_empty();
            let capacity_names: Vec<Arc<str>> = if uses_lookup {
                capacity_lookup.keys().filter(|name| group_of(name) == key).cloned().collect()
            } else {
                Vec::new()
            };
            // No lookup entry (e.g. its input was reloaded): judge the pool by its active members.
            // An unknown member limit stays unknown for the pool sum and never counts as unlimited.
            let unknown_limit = !uses_lookup && members.iter().any(|row| row.max.is_none());
            let (max, unlimited): (Option<u32>, bool) = if unknown_limit {
                (None, false)
            } else if uses_lookup {
                (Some(lookup_limits.iter().map(|limit| u32::from(*limit)).sum()), lookup_limits.contains(&0))
            } else {
                let limits: Vec<u16> = members.iter().map(|row| row.max.unwrap_or(0)).collect();
                (Some(limits.iter().map(|limit| u32::from(*limit)).sum()), limits.contains(&0))
            };
            let max_value = max.unwrap_or(0);
            let capacity_len = if uses_lookup { capacity_names.len() } else { members.len() };
            // Connections still draining on an account that no longer offers capacity (a root disabled while
            // streaming) are not part of the pool's utilization; they stay visible as member rows.
            let current: usize = members
                .iter()
                .filter(|row| !uses_lookup || capacity_lookup.contains_key(&row.name))
                .map(|row| row.current)
                .sum();
            // Grace connections over one member limit do not take the whole pool with them: the pool is
            // only bad when every usable member is at its own limit.
            let capped: usize = if uses_lookup {
                capacity_names
                    .iter()
                    .map(|name| {
                        let member_current = members.iter().find(|row| &row.name == name).map_or(0, |row| row.current);
                        let member_max = capacity_lookup.get(name).copied().unwrap_or(0);
                        member_current.min(usize::from(member_max))
                    })
                    .sum()
            } else {
                members.iter().map(|row| row.current.min(usize::from(row.max.unwrap_or(0)))).sum()
            };
            let signal = if unknown_limit {
                Signal::Warn
            } else if unlimited {
                Signal::Ok
            } else if max_value > 0 && capped >= max_value as usize {
                Signal::Bad
            } else if max_value > 0 && current.saturating_mul(10) >= (max_value as usize).saturating_mul(8) {
                Signal::Warn
            } else {
                Signal::Ok
            };
            let single_capacity = if uses_lookup && capacity_names.len() == 1 { capacity_names.first() } else { None };
            let show_members = unknown_limit
                || capacity_len > 1
                || members.iter().any(|row| single_capacity.is_some_and(|name| &row.name != name));
            let members = if show_members {
                members
                    .into_iter()
                    .map(|row| ProviderRow {
                        name: row.name.clone(),
                        current: row.current,
                        max: row.max,
                        signal: row.signal,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ProviderGroupRow { name: key, current, max, signal, members }
        })
        .collect()
}

/// Formats one provider value. `None` is an unknown limit (the account is not in the capacity
/// lookup), `Some(0)` is unlimited, and `Some(limit)` is a finite limit.
fn format_provider_value(current: usize, max: Option<u32>) -> String {
    match max {
        None => format!("{current} / -"),
        Some(0) => format!("{current} / \u{221e}"),
        Some(limit) => format!("{current} / {limit}"),
    }
}

/// Slots are built from the configured enabled members, not from the live
/// connection rows: an idle fallback still offers capacity and must keep its
/// group from being marked saturated.
fn compute_saturated(
    capacity_lookup: &HashMap<Arc<str>, u16>,
    connections: Option<&BTreeMap<Arc<str>, usize>>,
    group_lookup: &HashMap<Arc<str>, Arc<str>>,
) -> bool {
    shared::model::provider_saturation::is_exhausted(
        capacity_lookup.iter().map(|(name, max)| shared::model::provider_saturation::ProviderSlot {
            name: name.clone(),
            max_connections: *max,
            current: connections.and_then(|map| map.get(name)).copied().unwrap_or(0),
        }),
        group_lookup,
    )
}

fn compute_health(ws_connected: Option<bool>, has_status: bool, backend_ok: bool, saturated: bool) -> Health {
    if ws_connected == Some(false) {
        Health::Unhealthy
    } else if ws_connected.is_none() || !has_status {
        Health::Unknown
    } else if !backend_ok {
        Health::Unhealthy
    } else if saturated {
        Health::Degraded
    } else {
        Health::Healthy
    }
}

fn build_provider_capacity_lookup(config_ctx: &Option<ConfigContext>) -> HashMap<Arc<str>, u16> {
    let now_secs = i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX);
    build_provider_capacity_lookup_at(config_ctx, now_secs)
}

fn build_provider_capacity_lookup_at(config_ctx: &Option<ConfigContext>, now_secs: i64) -> HashMap<Arc<str>, u16> {
    config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .map(|cfg| {
            let mut map = HashMap::new();
            for input in &cfg.sources.inputs {
                if !input.enabled {
                    continue;
                }
                // Only usable slots add capacity: a disabled or expired account takes no new streams.
                for slot in input.account_slots().filter(|slot| slot.is_usable_at(now_secs)) {
                    map.insert(slot.name.clone(), slot.max_connections);
                }
            }
            map
        })
        .unwrap_or_default()
}

fn build_input_group_lookup(config_ctx: &Option<ConfigContext>) -> HashMap<Arc<str>, Arc<str>> {
    config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .map(|cfg| shared::model::provider_saturation::build_group_lookup(&cfg.sources.inputs))
        .unwrap_or_default()
}

fn format_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

#[derive(Default)]
struct OpenConditions {
    badge_hover: bool,
    panel_hover: bool,
    focus: bool,
    dismissed: bool,
}

impl OpenConditions {
    fn wants_open(&self) -> bool { !self.dismissed && (self.badge_hover || self.panel_hover || self.focus) }
}

type CloseTimer = Rc<RefCell<Option<Timeout>>>;

fn schedule_close(timer: &CloseTimer, conditions: Rc<RefCell<OpenConditions>>, open: UseStateHandle<bool>) {
    *timer.borrow_mut() = Some(Timeout::new(180, move || {
        if !conditions.borrow().wants_open() {
            open.set(false);
        }
    }));
}

#[component]
pub fn HealthBanner() -> Html {
    let translate = use_translation();
    let status_ctx = use_context::<StatusContext>();
    let config_ctx = use_context::<ConfigContext>();
    let banner_ref = use_node_ref();
    let panel_ref = use_node_ref();
    let conditions = use_mut_ref(OpenConditions::default);
    let close_timer = use_mut_ref(|| None::<Timeout>);
    let popover_open = use_state(|| false);
    let now_ms = use_state(js_sys::Date::now);

    let ws_connected = use_websocket_status();

    let status = status_ctx.as_ref().and_then(|ctx| ctx.status.clone());
    let has_status = status.is_some();
    let ws_status = Some(*ws_connected);
    let max_lookup = {
        let config_ctx = config_ctx.clone();
        use_memo(config_ctx, build_provider_capacity_lookup)
    };
    let group_lookup = {
        let config_ctx = config_ctx.clone();
        use_memo(config_ctx, build_input_group_lookup)
    };

    let mut provider_rows: Vec<ProviderRow> = Vec::new();
    let backend_ok = match &status {
        Some(stats) => {
            if let Some(map) = &stats.active_provider_connections {
                for (name, current) in map {
                    let max = max_lookup.get(name.as_ref()).copied();
                    if *current == 0 && max.is_none_or(|limit| limit == 0) {
                        continue;
                    }
                    let signal = match max {
                        Some(limit) if limit > 0 => {
                            let ratio = *current as f64 / f64::from(limit);
                            if ratio >= 1.0 {
                                Signal::Bad
                            } else if ratio >= CAPACITY_WARN_RATIO {
                                Signal::Warn
                            } else {
                                Signal::Ok
                            }
                        }
                        _ => Signal::Ok,
                    };
                    provider_rows.push(ProviderRow { name: name.clone(), current: *current, max, signal });
                }
            }
            stats.status == "ok"
        }
        None => true,
    };
    let saturated = compute_saturated(
        &max_lookup,
        status.as_ref().and_then(|stats| stats.active_provider_connections.as_ref()),
        &group_lookup,
    );

    let health = compute_health(ws_status, has_status, backend_ok, saturated);

    let last_change = use_state(js_sys::Date::now);
    {
        let last_change = last_change.clone();
        let now_ms = now_ms.clone();
        use_effect_with(health, move |_| {
            let now = js_sys::Date::now();
            last_change.set(now);
            now_ms.set(now);
            || ()
        });
    }
    {
        let popover_open = popover_open.clone();
        let now_ms = now_ms.clone();
        use_effect_with(*popover_open, move |is_open| {
            let interval = if *is_open {
                now_ms.set(js_sys::Date::now());
                Some(Interval::new(1000, move || now_ms.set(js_sys::Date::now())))
            } else {
                None
            };
            move || drop(interval)
        });
    }
    let elapsed_secs = (((*now_ms) - *last_change) / 1000.0).max(0.0) as u64;

    let label = match health {
        Health::Healthy => translate.t("LABEL.HEALTH_HEALTHY"),
        Health::Degraded => translate.t("LABEL.HEALTH_DEGRADED"),
        Health::Unhealthy => translate.t("LABEL.HEALTH_UNHEALTHY"),
        Health::Unknown => translate.t("LABEL.HEALTH_UNKNOWN"),
    };
    let aria_label = format!("{}: {label}", translate.t("LABEL.HEALTH_BANNER"));

    let dismiss = {
        let open = popover_open.clone();
        let conditions = conditions.clone();
        let timer = close_timer.clone();
        let panel = panel_ref.clone();
        let badge = banner_ref.clone();
        Callback::from(move |()| {
            let focused_badge = web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| document.active_element())
                .zip(badge.cast::<web_sys::Element>())
                .is_some_and(|(active, badge)| badge.contains(Some(&active)));
            {
                let mut conditions = conditions.borrow_mut();
                conditions.dismissed = true;
                conditions.panel_hover = false;
                conditions.focus = focused_badge;
            }
            timer.borrow_mut().take();
            if let Some(panel) = panel.cast::<web_sys::Element>() {
                let _ = panel.remove_attribute("data-positioned");
            }
            open.set(false);
        })
    };
    let onclick = {
        let dismiss = dismiss.clone();
        Callback::from(move |_| {
            dismiss.emit(());
            set_location_hash(ViewType::Stats.as_str());
        })
    };
    let onkeydown = {
        let dismiss = dismiss.clone();
        Callback::from(move |e: KeyboardEvent| {
            if e.key() == "Enter" || e.key() == " " {
                e.prevent_default();
                dismiss.emit(());
                set_location_hash(ViewType::Stats.as_str());
            }
        })
    };
    let hover = |panel: bool, enter: bool| {
        let conditions = conditions.clone();
        let timer = close_timer.clone();
        let open = popover_open.clone();
        Callback::from(move |_: MouseEvent| {
            {
                let mut conditions = conditions.borrow_mut();
                if panel {
                    conditions.panel_hover = enter;
                } else {
                    conditions.badge_hover = enter;
                }
                if enter {
                    conditions.dismissed = false;
                }
            }
            timer.borrow_mut().take();
            if enter {
                open.set(true);
            } else {
                schedule_close(&timer, conditions.clone(), open.clone());
            }
        })
    };
    let onfocus = {
        let conditions = conditions.clone();
        let timer = close_timer.clone();
        let open = popover_open.clone();
        Callback::from(move |_: FocusEvent| {
            let mut conditions = conditions.borrow_mut();
            conditions.focus = true;
            conditions.dismissed = false;
            timer.borrow_mut().take();
            open.set(true);
        })
    };
    let onblur = {
        let conditions = conditions.clone();
        let timer = close_timer.clone();
        let open = popover_open.clone();
        let badge = banner_ref.clone();
        let panel = panel_ref.clone();
        Callback::from(move |event: FocusEvent| {
            use wasm_bindgen::JsCast;
            let target = event.related_target().and_then(|target| target.dyn_into::<web_sys::Node>().ok());
            conditions.borrow_mut().focus = target.as_ref().is_some_and(|target| {
                [badge.cast::<web_sys::Element>(), panel.cast::<web_sys::Element>()]
                    .into_iter()
                    .flatten()
                    .any(|element| element.contains(Some(target)))
            });
            schedule_close(&timer, conditions.clone(), open.clone());
        })
    };
    let on_focus_change = {
        let conditions = conditions.clone();
        let timer = close_timer.clone();
        let open = popover_open.clone();
        Callback::from(move |focused: bool| {
            {
                let mut conditions = conditions.borrow_mut();
                if conditions.focus == focused {
                    return;
                }
                conditions.focus = focused;
            }
            timer.borrow_mut().take();
            if !focused {
                schedule_close(&timer, conditions.clone(), open.clone());
            }
        })
    };
    {
        let timer = close_timer.clone();
        use_effect_with((), move |()| move || drop(timer.borrow_mut().take()));
    }

    // Popover signal rows.
    let ws_signal = match ws_status {
        Some(true) => Some(Signal::Ok),
        Some(false) => Some(Signal::Bad),
        None => None,
    };
    let ws_value = match ws_status {
        Some(true) => translate.t("LABEL.HEALTH_CONNECTED"),
        Some(false) => translate.t("LABEL.HEALTH_DISCONNECTED"),
        None => translate.t("LABEL.HEALTH_UNKNOWN"),
    };

    let group_rows = group_provider_rows(&provider_rows, &max_lookup, &group_lookup);
    let providers_summary = if !has_status {
        translate.t("LABEL.HEALTH_UNKNOWN")
    } else if group_rows.is_empty() {
        translate.t("LABEL.HEALTH_PROVIDERS_NONE")
    } else {
        let warn_count = group_rows.iter().filter(|group| group.signal != Signal::Ok).count();
        if warn_count == 0 {
            translate.t("LABEL.HEALTH_PROVIDERS_OK")
        } else {
            format!("{warn_count}/{}", group_rows.len())
        }
    };

    let provider_line = |name: &Arc<str>, current: usize, limit: Option<u32>, signal: Signal, member: bool| {
        let ratio = match limit {
            Some(limit) if limit > 0 => (current as f64 / f64::from(limit)).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let value = format_provider_value(current, limit);
        let class = if member {
            "tp__health-banner__provider tp__health-banner__provider--member"
        } else {
            "tp__health-banner__provider"
        };
        html! {
            <div class={class}>
                <span class={classes!("tp__health-banner__signal", signal.modifier())} aria-hidden="true" />
                <span class="tp__health-banner__provider-name">{ name.to_string() }</span>
                <progress class={classes!("tp__health-banner__bar", signal.modifier())}
                    aria-hidden="true" max="1" value={ratio.to_string()} />
                <bdi class="tp__health-banner__provider-value" dir="ltr">{ value }</bdi>
            </div>
        }
    };
    let provider_detail = group_rows
        .iter()
        .map(|group| {
            html! {
                <>
                    { provider_line(
                        &group.name,
                        group.current,
                        group.max,
                        group.signal,
                        false,
                    ) }
                    { for group.members.iter().map(|row| {
                        provider_line(&row.name, row.current, row.max.map(u32::from), row.signal, true)
                    }) }
                </>
            }
        })
        .collect::<Html>();

    let backend_row = has_status.then(|| {
        let backend_signal = if backend_ok { Signal::Ok } else { Signal::Bad };
        let backend_value = status.as_ref().map_or_else(|| "n/a".to_string(), |s| s.status.clone());
        html! {
            <div class="tp__health-banner__row">
                <span class={classes!("tp__health-banner__signal", backend_signal.modifier())} aria-hidden="true" />
                <span class="tp__health-banner__row-label">{ translate.t("LABEL.HEALTH_BACKEND") }</span>
                <span class="tp__health-banner__row-value">{ backend_value }</span>
            </div>
        }
    });

    html! {
        <>
        <div
            ref={banner_ref.clone()}
            class={classes!("tp__health-banner", health.modifier())}
            role="button"
            aria-label={aria_label}
            aria-expanded={popover_open.to_string()}
            aria-controls={(*popover_open).then_some(DETAILS_ID)}
            aria-describedby={(*popover_open).then_some(DETAILS_ID)}
            tabindex="0"
            onclick={onclick}
            onkeydown={onkeydown}
            onmouseenter={hover(false, true)}
            onmouseleave={hover(false, false)}
            onfocus={onfocus.clone()}
            onblur={onblur.clone()}
        >
            <span class="tp__health-banner__dot" aria-hidden="true" />
            <span class="tp__health-banner__label" role="status" aria-live="polite" aria-atomic="true">{ label }</span>
        </div>
        if *popover_open {
            <HealthPopover anchor={banner_ref} panel={panel_ref} label={translate.t("LABEL.HEALTH_BANNER")}
                on_close={dismiss} on_focus_change={on_focus_change}
                onmouseenter={hover(true, true)} onmouseleave={hover(true, false)}
                onfocus={onfocus} onblur={onblur}>
                <div class="tp__health-banner__popover-head">
                    <span class="tp__health-banner__popover-title">{ translate.t("LABEL.HEALTH_BANNER") }</span>
                    <span class="tp__health-banner__popover-since">{ format_elapsed(elapsed_secs) }</span>
                </div>
                <div class="tp__health-banner__row">
                    <span class={classes!("tp__health-banner__signal", ws_signal.map(Signal::modifier))} aria-hidden="true" />
                    <span class="tp__health-banner__row-label">{ translate.t("LABEL.HEALTH_WEBSOCKET") }</span>
                    <span class="tp__health-banner__row-value">{ ws_value }</span>
                </div>
                { backend_row.unwrap_or_default() }
                <div class="tp__health-banner__row">
                    <span class="tp__health-banner__row-label">{ translate.t("LABEL.HEALTH_PROVIDERS") }</span>
                    <span class="tp__health-banner__row-value">{ providers_summary }</span>
                </div>
                if !provider_rows.is_empty() {
                    <div class="tp__health-banner__providers" tabindex="0" role="region"
                        aria-label={translate.t("LABEL.HEALTH_PROVIDERS")}>
                        { provider_detail }
                    </div>
                }
            </HealthPopover>
        }
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::{compute_health, compute_saturated, Health, OpenConditions};
    use std::{
        collections::{BTreeMap, HashMap},
        sync::Arc,
    };

    #[test]
    fn health_banner_escape_stays_dismissed_until_a_new_entry_or_focus() {
        let mut conditions = OpenConditions { badge_hover: true, focus: true, ..Default::default() };
        assert!(conditions.wants_open());
        conditions.dismissed = true;
        assert!(!conditions.wants_open());
        conditions.badge_hover = false;
        conditions.focus = false;
        assert!(!conditions.wants_open());
        conditions.panel_hover = true;
        conditions.dismissed = false;
        assert!(conditions.wants_open());
    }

    #[test]
    fn health_banner_reading_or_focus_keeps_panel_open_after_leaving_badge() {
        let mut conditions = OpenConditions { panel_hover: true, ..Default::default() };
        assert!(conditions.wants_open());
        conditions.panel_hover = false;
        conditions.focus = true;
        assert!(conditions.wants_open());
        conditions.focus = false;
        assert!(!conditions.wants_open());
    }

    #[test]
    fn compute_health_starts_unknown_without_websocket_status() {
        assert_eq!(compute_health(None, true, true, false), Health::Unknown);
    }

    #[test]
    fn compute_health_marks_websocket_disconnect_unhealthy() {
        assert_eq!(compute_health(Some(false), true, true, false), Health::Unhealthy);
    }

    #[test]
    fn compute_health_marks_backend_down_unhealthy() {
        assert_eq!(compute_health(Some(true), true, false, false), Health::Unhealthy);
    }

    #[test]
    fn compute_health_marks_all_groups_exhausted_degraded() {
        assert_eq!(compute_health(Some(true), true, true, true), Health::Degraded);
    }

    #[test]
    fn compute_health_primary_busy_with_available_fallback_is_healthy() {
        assert_eq!(compute_health(Some(true), true, true, false), Health::Healthy);
    }

    #[test]
    fn saturated_alias_with_free_pool_capacity_is_not_a_pool_warning() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        let capacity = std::collections::HashMap::from([(name("pool"), 5_u16), (name("pool_alias"), 1_u16)]);
        let group_lookup =
            std::collections::HashMap::from([(name("pool"), name("pool")), (name("pool_alias"), name("pool"))]);
        let rows = vec![ProviderRow { name: name("pool_alias"), current: 1, max: Some(1), signal: Signal::Bad }];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].current, 1);
        assert_eq!(groups[0].max, Some(6), "the pool sums every enabled member, idle ones included");
        assert!(matches!(groups[0].signal, Signal::Ok), "1 of 6 in use is not a pool warning");
        assert_eq!(groups[0].members.len(), 1, "members are listed for a multi-account pool");
    }

    #[test]
    fn draining_connections_of_a_disabled_root_do_not_count_against_the_pool() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        // The root is account-disabled: no capacity entry, but two streams are still draining on it.
        let capacity = std::collections::HashMap::from([(name("pool_alias"), 1_u16)]);
        let group_lookup =
            std::collections::HashMap::from([(name("pool"), name("pool")), (name("pool_alias"), name("pool"))]);
        let rows = vec![ProviderRow { name: name("pool"), current: 2, max: None, signal: Signal::Ok }];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups[0].current, 0, "draining root streams are not pool utilization");
        assert_eq!(groups[0].max, Some(1));
        assert!(matches!(groups[0].signal, Signal::Ok), "the idle alias is available");
    }

    #[test]
    fn single_account_input_has_no_member_rows() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name: Arc<str> = Arc::from("solo");
        let capacity = std::collections::HashMap::from([(name.clone(), 2_u16)]);
        let group_lookup = std::collections::HashMap::from([(name.clone(), name.clone())]);
        let rows = vec![ProviderRow { name: name.clone(), current: 2, max: Some(2), signal: Signal::Bad }];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert!(matches!(groups[0].signal, Signal::Bad), "2 of 2 in use is saturated");
        assert!(groups[0].members.is_empty());
    }

    #[test]
    fn draining_root_stays_visible_when_only_one_alias_offers_capacity() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        // The root is account-disabled and still draining two streams; the idle alias is the only capacity.
        let capacity = std::collections::HashMap::from([(name("pool_alias"), 1_u16)]);
        let group_lookup =
            std::collections::HashMap::from([(name("pool"), name("pool")), (name("pool_alias"), name("pool"))]);
        let rows = vec![
            ProviderRow { name: name("pool"), current: 2, max: None, signal: Signal::Ok },
            ProviderRow { name: name("pool_alias"), current: 0, max: Some(1), signal: Signal::Ok },
        ];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].current, 0, "draining streams stay out of pool utilization");
        assert_eq!(groups[0].max, Some(1));
        assert!(matches!(groups[0].signal, Signal::Ok), "the idle alias is available");
        assert_eq!(groups[0].members.len(), 2, "member rows stay visible for the draining root");
        assert_eq!(groups[0].members[0].name.as_ref(), "pool");
        assert_eq!(groups[0].members[0].current, 2);
        assert_eq!(groups[0].members[0].max, None, "the draining root has no limit to show");
    }

    #[test]
    fn grace_overage_with_a_free_root_slot_is_warn_not_bad() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        let capacity = std::collections::HashMap::from([(name("pool"), 1_u16), (name("pool_alias"), 1_u16)]);
        let group_lookup =
            std::collections::HashMap::from([(name("pool"), name("pool")), (name("pool_alias"), name("pool"))]);
        let rows = vec![
            ProviderRow { name: name("pool"), current: 0, max: Some(1), signal: Signal::Ok },
            ProviderRow { name: name("pool_alias"), current: 2, max: Some(1), signal: Signal::Bad },
        ];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].current, 2);
        assert_eq!(groups[0].max, Some(2));
        assert!(matches!(groups[0].signal, Signal::Warn), "the root still has a free slot, so the pool is not bad");
        assert_eq!(groups[0].members.len(), 2);
    }

    #[test]
    fn every_member_at_its_limit_is_bad() {
        use super::{group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        let capacity = std::collections::HashMap::from([(name("pool"), 1_u16), (name("pool_alias"), 1_u16)]);
        let group_lookup =
            std::collections::HashMap::from([(name("pool"), name("pool")), (name("pool_alias"), name("pool"))]);
        let rows = vec![
            ProviderRow { name: name("pool"), current: 1, max: Some(1), signal: Signal::Bad },
            ProviderRow { name: name("pool_alias"), current: 1, max: Some(1), signal: Signal::Bad },
        ];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups[0].current, 2);
        assert_eq!(groups[0].max, Some(2));
        assert!(matches!(groups[0].signal, Signal::Bad), "no member has a free slot");
    }

    #[test]
    fn expired_root_adds_no_capacity_but_usable_alias_does() {
        use super::build_provider_capacity_lookup_at;
        use crate::app::context::ConfigContext;
        use shared::model::{AppConfigDto, ConfigInputAliasDto, ConfigInputDto};
        use std::{rc::Rc, sync::Arc};
        let input = ConfigInputDto {
            name: Arc::from("pool"),
            enabled: true,
            max_connections: 1,
            exp_date: Some(999),
            aliases: Some(vec![ConfigInputAliasDto {
                name: Arc::from("pool_alias"),
                enabled: true,
                max_connections: 1,
                exp_date: Some(2_000),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut app_config = AppConfigDto::default();
        app_config.sources.inputs = vec![input];
        let config_ctx = ConfigContext { config: Some(Rc::new(app_config)), api_proxy: None };

        let lookup = build_provider_capacity_lookup_at(&Some(config_ctx), 1_000);
        assert_eq!(lookup, HashMap::from([(Arc::from("pool_alias"), 1_u16)]));
    }

    #[test]
    fn idle_fallback_capacity_keeps_group_from_saturating() {
        let capacity = HashMap::from([(Arc::from("main"), 1u16), (Arc::from("fallback"), 5u16)]);
        let groups =
            HashMap::from([(Arc::from("main"), Arc::from("main")), (Arc::from("fallback"), Arc::from("main"))]);
        // Only "main" carries a connection; "fallback" is idle and absent from
        // the live connection map.
        let mut connections = BTreeMap::new();
        connections.insert(Arc::from("main"), 1usize);
        assert!(!compute_saturated(&capacity, Some(&connections), &groups));
        connections.insert(Arc::from("fallback"), 5usize);
        assert!(compute_saturated(&capacity, Some(&connections), &groups));
    }

    #[test]
    fn pool_without_usable_capacity_shows_unknown_limit_and_keeps_member_row() {
        use super::{format_provider_value, group_provider_rows, ProviderRow, Signal};
        use std::sync::Arc;
        let name = |text: &str| -> Arc<str> { Arc::from(text) };
        // No member offers capacity (for example the account is disabled) and two streams still drain.
        let capacity = std::collections::HashMap::new();
        let group_lookup = std::collections::HashMap::from([(name("pool"), name("pool"))]);
        let rows = vec![ProviderRow { name: name("pool"), current: 2, max: None, signal: Signal::Ok }];

        let groups = group_provider_rows(&rows, &capacity, &group_lookup);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].current, 2);
        assert_eq!(groups[0].max, None, "an unknown limit stays unknown and is not unlimited");
        assert_eq!(format_provider_value(groups[0].current, groups[0].max), "2 / -");
        assert!(matches!(groups[0].signal, Signal::Warn), "an unknown limit is not Ok");
        assert_eq!(groups[0].members.len(), 1, "the member row stays visible");
        assert_eq!(groups[0].members[0].max, None, "the member keeps its unknown limit");
    }

    #[test]
    fn provider_value_without_a_limit_is_not_shown_as_unlimited() {
        use super::format_provider_value;
        assert_eq!(format_provider_value(2, None), "2 / -");
        assert_eq!(format_provider_value(2, Some(0)), "2 / \u{221e}");
        assert_eq!(format_provider_value(2, Some(5)), "2 / 5");
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod browser_tests {
    use super::*;
    use crate::{hooks::ServiceContext, i18n::I18nProvider, services::FlagsService};
    use gloo_timers::future::TimeoutFuture;
    use shared::model::StatusCheck;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::wasm_bindgen_test;
    use web_sys::{Element, HtmlElement, KeyboardEventInit};

    #[component]
    fn FocusHarness() -> Html {
        let services = use_state(|| ServiceContext::new(&Default::default(), FlagsService::new()));
        let status = StatusContext {
            status: Some(Rc::new(StatusCheck {
                active_provider_connections: Some(BTreeMap::from([(Arc::from("Provider"), 1)])),
                ..StatusCheck::default()
            })),
            system_info: None,
        };
        html! {
            <ContextProvider<UseStateHandle<ServiceContext>> context={services}>
                <ContextProvider<StatusContext> context={status}>
                    <I18nProvider supported_languages={Vec::new()}>
                        <style>{".tp__health-banner__popover { position: fixed; top: 0; left: 0; }"}</style>
                        <HealthBanner />
                        <button id="health-test-next">{"Next"}</button>
                    </I18nProvider>
                </ContextProvider<StatusContext>>
            </ContextProvider<UseStateHandle<ServiceContext>>>
        }
    }

    fn element(root: &Element, selector: &str) -> HtmlElement {
        root.query_selector(selector).unwrap().expect(selector).dyn_into().unwrap()
    }

    #[wasm_bindgen_test(async)]
    async fn escape_closes_health_popup_and_restores_focus_only_from_inside() {
        let document = gloo_utils::document();
        let root = document.create_element("div").unwrap();
        root.set_attribute("style", "position:fixed;top:20px;left:20px").unwrap();
        document.body().unwrap().append_child(&root).unwrap();
        let handle = yew::Renderer::<FocusHarness>::with_root(root.clone()).render();
        TimeoutFuture::new(0).await;

        let badge = element(&root, ".tp__health-banner");
        let next = element(&root, "#health-test-next");
        let escape = KeyboardEventInit::new();
        escape.set_key("Escape");
        escape.set_bubbles(true);

        for selector in ["#tp-health-details", ".tp__health-banner__providers", "#health-test-next"] {
            next.focus().unwrap();
            badge.focus().unwrap();
            TimeoutFuture::new(0).await;
            assert_eq!(badge.get_attribute("aria-expanded").as_deref(), Some("true"), "before Escape from {selector}");
            let target = element(&root, selector);
            target.focus().unwrap();
            assert_eq!(document.active_element(), Some(target.clone().into()));
            target
                .dispatch_event(&KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &escape).unwrap())
                .unwrap();
            TimeoutFuture::new(0).await;

            let expected = if target == next { &next } else { &badge };
            assert_eq!(document.active_element().as_ref(), Some(expected.as_ref()), "Escape from {selector}");
            assert_eq!(badge.get_attribute("aria-expanded").as_deref(), Some("false"));
            assert!(root.query_selector("#tp-health-details").unwrap().is_none());
        }

        handle.destroy();
        TimeoutFuture::new(0).await;
        root.remove();
    }
}
