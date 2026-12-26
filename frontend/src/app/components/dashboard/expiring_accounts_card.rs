use crate::{
    app::components::{playlist::local_offset_secs, ActionCard, TextButton},
    hooks::use_service_context,
    i18n::use_translation,
    model::EventMessage,
    utils::set_location_hash,
};
use gloo_timers::callback::{Interval, Timeout};
use shared::{
    model::{expiry_days_left, view_type::ViewType, ExpirationEntryDto, ExpirationKind, ExpirationsDto, Permission},
    utils::{current_time_secs, unix_ts_to_str},
};
use std::{cell::RefCell, rc::Rc};
use yew::prelude::*;

const EVENT_DELAY_MS: u32 = 500;
const REFRESH_INTERVAL_MS: u32 = 600_000;

#[component]
pub fn ExpiringAccountsCard() -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let can_see =
        services.auth.has_permission(Permission::SourceRead) || services.auth.has_permission(Permission::UserRead);
    let data = use_state(|| None::<Rc<ExpirationsDto>>);
    let load_failed = use_state(|| false);
    // Guards against a late answer replacing a newer one (see user_table).
    let last_request = use_mut_ref(|| 0_u32);

    let reload = {
        let services = services.clone();
        let data = data.clone();
        let load_failed = load_failed.clone();
        let last_request = last_request.clone();
        Callback::from(move |()| {
            let services = services.clone();
            let data = data.clone();
            let load_failed = load_failed.clone();
            let last_request = last_request.clone();
            let generation = {
                let mut current = last_request.borrow_mut();
                *current += 1;
                *current
            };
            wasm_bindgen_futures::spawn_local(async move {
                let response = services.expirations.get().await;
                if generation != *last_request.borrow() {
                    return;
                }
                match response {
                    Ok(dto) => {
                        load_failed.set(false);
                        data.set(Some(Rc::new(dto)));
                    }
                    // A failed reload keeps the list already on screen; only
                    // a first load that fails shows the failure text.
                    Err(_) => {
                        if (*data).is_none() {
                            load_failed.set(true);
                        }
                    }
                }
            });
        })
    };

    {
        let services = services.clone();
        let reload = reload.clone();
        use_effect_with(can_see, move |&can_see| {
            let subscription = can_see.then(|| {
                reload.emit(());
                // Many users can expire at once, one request after the last event is enough.
                let pending = RefCell::new(None::<Timeout>);
                let reload = reload.clone();
                services.event.subscribe(move |message| match message {
                    EventMessage::ConfigChange(_)
                    | EventMessage::UserExpiry(_)
                    | EventMessage::WebSocketStatus(true) => {
                        let reload = reload.clone();
                        pending.replace(Some(Timeout::new(EVENT_DELAY_MS, move || reload.emit(()))));
                    }
                    _ => {}
                })
            });
            // Accounts enter the period with time alone.
            let refresh = can_see.then(|| Interval::new(REFRESH_INTERVAL_MS, move || reload.emit(())));
            move || {
                drop(refresh);
                if let Some(subscription) = subscription {
                    services.event.unsubscribe(subscription);
                }
            }
        });
    }

    if !can_see {
        return Html::default();
    }

    let subtitle = match &*data {
        Some(dto) if dto.entries.is_empty() => {
            translate.t("LABEL.EXPIRY_NONE_IN_DAYS").replace("{days}", &dto.days.to_string())
        }
        Some(dto) => translate.t("LABEL.EXPIRY_COUNT").replace("{count}", &dto.total.to_string()),
        None if *load_failed => translate.t("LABEL.EXPIRY_LOAD_FAILED"),
        None => String::new(),
    };

    let now = i64::try_from(current_time_secs()).unwrap_or(i64::MAX);
    let rows = match &*data {
        Some(dto) if !dto.entries.is_empty() => {
            let rows = dto
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| expiry_row(entry, index, now, &translate))
                .collect::<Html>();
            html! { <div class="tp__expiring-card__list">{ rows }</div> }
        }
        _ => Html::default(),
    };

    html! {
        <ActionCard icon="Hourglass" classname="tp__expiring-card" title={translate.t("LABEL.EXPIRING_SOON")} subtitle={subtitle}>
            { rows }
        </ActionCard>
    }
}

fn expiry_row(entry: &ExpirationEntryDto, index: usize, now_secs: i64, translate: &crate::i18n::YewI18n) -> Html {
    let view = match entry.kind {
        ExpirationKind::Provider => ViewType::SourceEditor,
        ExpirationKind::User => ViewType::Users,
    };
    let expired = entry.expired || entry.expires_at <= now_secs;
    let remaining = if expired {
        translate.t("LABEL.EXPIRY_EXPIRED")
    } else {
        match expiry_days_left(entry.expires_at, now_secs, |secs| i64::from(local_offset_secs(secs))) {
            0 => translate.t("LABEL.EXPIRY_TODAY"),
            1 => translate.t("LABEL.EXPIRY_IN_ONE_DAY"),
            days => translate.t("LABEL.EXPIRY_IN_DAYS").replace("{days}", &days.to_string()),
        }
    };
    let class = if expired {
        "tp__expiring-card__row tp__expiring-card__row--expired"
    } else {
        "tp__expiring-card__row tp__expiring-card__row--soon"
    };
    let onclick = Callback::from(move |_: String| set_location_hash(view.as_str()));
    html! {
        <TextButton
            name={format!("expiry-{index}")}
            title={format!("{} ({}): {}", entry.name, entry.group, remaining)}
            class={class}
            hint={unix_ts_to_str(entry.expires_at)}
            onclick={onclick}
        />
    }
}
