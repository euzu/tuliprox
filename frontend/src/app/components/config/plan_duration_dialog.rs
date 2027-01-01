use crate::{
    app::components::{number_input::NumberInput, CustomDialog, TextButton},
    i18n::use_translation,
    utils::in_body,
};
use shared::utils::{parse_plan_duration, PlanDuration, PlanDurationError, MAX_PLAN_DURATION_PART};
use yew::prelude::*;

const MSG_PICKER_EMPTY: &str = "MESSAGES.VALIDATION.PLAN_EXPIRY_PICKER_EMPTY";
const MSG_PICKER_OUT_OF_RANGE: &str = "MESSAGES.VALIDATION.PLAN_EXPIRY_PICKER_OUT_OF_RANGE";

const DURATION_FIELDS: [(&str, &str); 6] = [
    ("plan_expiry_years", "LABEL.YEARS"),
    ("plan_expiry_months", "LABEL.MONTHS"),
    ("plan_expiry_weeks", "LABEL.WEEKS"),
    ("plan_expiry_days", "LABEL.DAYS"),
    ("plan_expiry_hours", "LABEL.HOURS"),
    ("plan_expiry_minutes", "LABEL.MINUTES"),
];

pub(crate) fn prefill_duration_parts(raw: &str) -> [Option<u64>; 6] {
    let Ok(PlanDuration::Span { years, months, weeks, days, hours, minutes }) = parse_plan_duration(raw) else {
        return [None; 6];
    };
    [years, months, weeks, days, hours, minutes].map(|value| (value > 0).then(|| u64::from(value)))
}

pub(crate) fn build_duration_from_parts(parts: [Option<u64>; 6]) -> Result<String, &'static str> {
    let mut converted = [0u32; 6];
    let max_part = u64::from(MAX_PLAN_DURATION_PART);
    for (idx, value) in parts.into_iter().enumerate() {
        let raw = value.unwrap_or(0);
        if raw > max_part {
            return Err(MSG_PICKER_OUT_OF_RANGE);
        }
        converted[idx] = u32::try_from(raw).map_err(|_| MSG_PICKER_OUT_OF_RANGE)?;
    }

    match PlanDuration::from_parts(converted[0], converted[1], converted[2], converted[3], converted[4], converted[5]) {
        Ok(span) => Ok(span.to_canonical_string()),
        Err(PlanDurationError::Empty) => Err(MSG_PICKER_EMPTY),
        Err(_) => Err(MSG_PICKER_OUT_OF_RANGE),
    }
}

#[derive(Properties, PartialEq)]
pub struct PlanDurationDialogProps {
    pub initial_value: String,
    pub on_apply: Callback<String>,
    pub on_cancel: Callback<()>,
}

#[component]
pub fn PlanDurationDialog(props: &PlanDurationDialogProps) -> Html {
    let translate = use_translation();
    let parts = use_state(|| prefill_duration_parts(&props.initial_value));
    let error = use_state(|| None::<&'static str>);

    {
        let parts = parts.clone();
        let error = error.clone();
        use_effect_with(props.initial_value.clone(), move |initial| {
            parts.set(prefill_duration_parts(initial));
            error.set(None);
            || ()
        });
    }

    let handle_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_: String| on_cancel.emit(()))
    };

    let handle_close = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |()| on_cancel.emit(()))
    };

    let handle_apply = {
        let parts = parts.clone();
        let error = error.clone();
        let on_apply = props.on_apply.clone();
        Callback::from(move |_: String| match build_duration_from_parts(*parts) {
            Ok(canonical) => {
                error.set(None);
                on_apply.emit(canonical);
            }
            Err(err_key) => error.set(Some(err_key)),
        })
    };

    let title = translate.t("LABEL.PLAN_EXPIRY_DURATION_TITLE");

    in_body(html! {
        <CustomDialog
            open={true}
            modal={true}
            class={Some("tp__plan-duration-dialog".to_string())}
            close_on_backdrop_click={false}
            on_close={Some(handle_close)}
            aria_label={Some(title.clone())}
        >
            <h2>{ title }</h2>
            <div class="tp__plan-duration-dialog__body">
                <div class="tp__plan-duration-dialog__grid">
                    { for DURATION_FIELDS.iter().enumerate().map(|(idx, (name, label_key))| {
                        let parts_state = parts.clone();
                        let error_state = error.clone();
                        let on_change_u64 = Callback::from(move |value: Option<u64>| {
                            let mut next = *parts_state;
                            next[idx] = value;
                            parts_state.set(next);
                            error_state.set(None);
                        });
                        html! {
                            <NumberInput
                                key={*name}
                                name={*name}
                                label={Some(translate.t(label_key))}
                                u64_value={(*parts)[idx]}
                                allow_empty_u64={true}
                                on_change_u64={Some(on_change_u64)}
                            />
                        }
                    }) }
                </div>
                {
                    if let Some(err_key) = *error {
                        html! { <span class="tp__input-error" role="alert">{ translate.t(err_key) }</span> }
                    } else {
                        Html::default()
                    }
                }
            </div>
            <div class="tp__dialog__toolbar">
                <div class="tp__dialog__toolbar-left">
                    <TextButton
                        class="secondary"
                        name="cancel_plan_duration"
                        icon="Cancel"
                        title={translate.t("LABEL.CANCEL")}
                        onclick={handle_cancel}
                    />
                </div>
                <div class="tp__dialog__toolbar-right">
                    <TextButton
                        class="primary"
                        name="apply_plan_duration"
                        icon="Accept"
                        title={translate.t("LABEL.APPLY")}
                        onclick={handle_apply}
                    />
                </div>
            </div>
        </CustomDialog>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefill_parses_span_and_clears_unlimited_or_invalid() {
        assert_eq!(prefill_duration_parts("1y 6M 10d"), [Some(1), Some(6), None, Some(10), None, None]);
        assert_eq!(prefill_duration_parts("1y2M3w4d5h6m"), [Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]);
        assert_eq!(prefill_duration_parts("unlimited"), [None; 6]);
        assert_eq!(prefill_duration_parts("UNLIMITED"), [None; 6]);
        assert_eq!(prefill_duration_parts("invalid"), [None; 6]);
        assert_eq!(prefill_duration_parts(""), [None; 6]);
    }

    #[test]
    fn build_duration_from_parts_builds_canonical_and_rejects_invalid() {
        assert_eq!(
            build_duration_from_parts([Some(1), Some(6), None, Some(10), Some(0), None]),
            Ok("1y6M10d".to_string())
        );
        assert_eq!(build_duration_from_parts([None, None, None, Some(10_000), None, None]), Ok("10000d".to_string()));
        assert_eq!(build_duration_from_parts([None; 6]), Err(MSG_PICKER_EMPTY));
        assert_eq!(build_duration_from_parts([Some(0); 6]), Err(MSG_PICKER_EMPTY));
        assert_eq!(
            build_duration_from_parts([None, None, None, Some(10_001), None, None]),
            Err(MSG_PICKER_OUT_OF_RANGE)
        );
    }
}
