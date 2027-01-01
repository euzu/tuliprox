use crate::app::components::{resolve_field_id, FieldWrapper};
use shared::utils::{format_float_localized, parse_localized_float};
use web_sys::{HtmlInputElement, KeyboardEvent};
use yew::{prelude::*, TargetCast};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsignedInputError {
    SyntaxOrOverflow,
    Range,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum I64InputDecision {
    Emit(Option<i64>),
    Restore,
    Intermediate,
}

pub(crate) fn decide_i64_input(
    raw: &str,
    allow_empty: bool,
    allow_intermediate: bool,
    min: Option<i64>,
    max: Option<i64>,
) -> I64InputDecision {
    let raw = raw.trim();
    if raw.is_empty() {
        if (min.is_some() || max.is_some()) && !allow_empty {
            I64InputDecision::Restore
        } else {
            I64InputDecision::Emit(None)
        }
    } else if raw == "-" && min.is_none_or(|min| min < 0) {
        // A lone minus is the first keystroke of a negative value.
        // Keep it in the field without emitting, so the digits
        // that follow can complete the number.
        I64InputDecision::Intermediate
    } else {
        match raw.parse::<i64>() {
            // With intermediates allowed the field is a free
            // edit: every parseable value goes to the caller,
            // which validates the final value. Restoring each
            // keystroke would make most values untypeable.
            Ok(value)
                if allow_intermediate || (min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max)) =>
            {
                I64InputDecision::Emit(Some(value))
            }
            // Unparseable text is not an intentional empty
            // value: pasting letters must restore the saved
            // value, never emit None and clear the setting.
            // An intentional empty input still emits None above.
            _ => I64InputDecision::Restore,
        }
    }
}

/// Whether leaving the field must restore the saved value: an
/// intermediate edit (a lone minus) never emitted, so the model
/// still holds the old value while the field shows the fragment.
#[must_use]
pub(crate) fn blur_restores_intermediate(
    raw: &str,
    allow_empty: bool,
    allow_intermediate: bool,
    min: Option<i64>,
    max: Option<i64>,
) -> bool {
    decide_i64_input(raw, allow_empty, allow_intermediate, min, max) == I64InputDecision::Intermediate
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FloatInputDecision {
    Emit(Option<f64>),
    Restore,
}

/// Decides one float field edit. Pasted text may carry letters
/// the keydown filter never sees: scientific notation such as
/// `1e2` would otherwise collapse to its digits inside the
/// localized parser (12) instead of being rejected. Only
/// digits, grouping underscores, decimal separators and one
/// leading sign reach the parser; anything else restores.
pub(crate) fn decide_float_input(raw: &str) -> FloatInputDecision {
    let raw = raw.trim();
    if raw.is_empty() {
        return FloatInputDecision::Emit(None);
    }
    let body = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    if body.is_empty() {
        // A lone sign is an intermediate keystroke.
        return FloatInputDecision::Emit(None);
    }
    if !body.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '_')) {
        return FloatInputDecision::Restore;
    }
    // Nonempty text that parses to nothing (for example a pasted
    // grouping underscore) restores the saved value: emitting None
    // would clear the setting as if the user had emptied the field.
    match parse_localized_float(raw) {
        Some(value) => FloatInputDecision::Emit(Some(value)),
        None => FloatInputDecision::Restore,
    }
}

/// Whether a keydown may reach the number field. Modified keys
/// pass through so browser shortcuts (select all, paste, copy)
/// keep working; pasted text still runs the input validation.
/// Soft keyboards often report no key at keydown; their text is
/// checked on input as well.
fn number_key_allowed(key: &str, ctrl: bool, meta: bool) -> bool {
    if ctrl || meta {
        return true;
    }
    key.chars().all(|c| c.is_ascii_digit())
        || matches!(
            key,
            "Backspace"
                | "Delete"
                | "ArrowLeft"
                | "ArrowRight"
                | "Tab"
                | "Enter"
                | "."
                | ","
                | "-"
                | "Unidentified"
                | "Process"
        )
}

/// Keyboard a phone should show. `None` keeps the full keyboard, which is the
/// only one with a minus sign for fields that may be negative.
fn number_input_mode(prefers_float: bool, prefers_u64: bool, min_i64: Option<i64>) -> Option<&'static str> {
    (!prefers_float && (prefers_u64 || min_i64.is_some_and(|min| min >= 0))).then_some("numeric")
}

pub(crate) fn parse_unsigned_input(
    raw: &str,
    allow_empty: bool,
    min: Option<u64>,
    max: Option<u64>,
) -> Result<Option<u64>, UnsignedInputError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return if allow_empty { Ok(None) } else { Err(UnsignedInputError::SyntaxOrOverflow) };
    }

    let value = raw.parse::<u64>().map_err(|_| UnsignedInputError::SyntaxOrOverflow)?;
    if min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max) {
        Err(UnsignedInputError::Range)
    } else {
        Ok(Some(value))
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct NumberInputProps {
    #[prop_or_default]
    pub name: String,
    #[prop_or_default]
    pub field_id: Option<String>,
    #[prop_or_default]
    pub label: Option<String>,
    #[prop_or_default]
    pub hint_key: Option<String>,
    #[prop_or_default]
    pub value: Option<i64>,
    #[prop_or_default]
    pub float_value: Option<f64>,
    #[prop_or_default]
    pub on_change: Callback<Option<i64>>,
    #[prop_or_default]
    pub on_change_float: Option<Callback<Option<f64>>>,
    #[prop_or_default]
    pub placeholder: String,
    #[prop_or_default]
    pub min_i64: Option<i64>,
    #[prop_or_default]
    pub max_i64: Option<i64>,
    #[prop_or_default]
    pub allow_empty_i64: bool,
    #[prop_or_default]
    pub allow_intermediate_i64: bool,
    #[prop_or_default]
    pub u64_value: Option<u64>,
    #[prop_or_default]
    pub on_change_u64: Option<Callback<Option<u64>>>,
    #[prop_or_default]
    pub min_u64: Option<u64>,
    #[prop_or_default]
    pub max_u64: Option<u64>,
    #[prop_or_default]
    pub allow_empty_u64: bool,
    #[prop_or_default]
    pub on_invalid_u64: Option<Callback<UnsignedInputError>>,
    #[prop_or_default]
    pub readonly: bool,
}

#[component]
pub fn NumberInput(props: &NumberInputProps) -> Html {
    let input_ref = use_node_ref();
    let label_text = props.label.clone().unwrap_or_default();
    let resolved_field_id = resolve_field_id(&props.field_id, &props.name, &label_text);

    {
        let input_ref = input_ref.clone();
        let deps = (props.value, props.float_value, props.u64_value, props.on_change_u64.is_some());
        use_effect_with(deps, move |(int_val, float_val, u64_val, prefers_u64)| {
            if let Some(input) = input_ref.cast::<HtmlInputElement>() {
                let new_value = if *prefers_u64 {
                    u64_val.map(|value| value.to_string()).unwrap_or_default()
                } else {
                    float_val
                        .map(|f| format_float_localized(f, 4, true))
                        .or_else(|| int_val.map(|v| v.to_string()))
                        .unwrap_or_default()
                };
                input.set_value(&new_value);
            }
            || ()
        });
    }

    let prefers_float = props.on_change_float.is_some();
    let prefers_u64 = props.on_change_u64.is_some();
    let on_input = {
        let onchange_int = props.on_change.clone();
        let onchange_float = props.on_change_float.clone();
        let onchange_u64 = props.on_change_u64.clone();
        let on_invalid_u64 = props.on_invalid_u64.clone();
        let int_value = props.value;
        let float_value = props.float_value;
        let min_i64 = props.min_i64;
        let max_i64 = props.max_i64;
        let allow_empty_i64 = props.allow_empty_i64;
        let allow_intermediate_i64 = props.allow_intermediate_i64;
        let u64_value = props.u64_value;
        let min_u64 = props.min_u64;
        let max_u64 = props.max_u64;
        let allow_empty_u64 = props.allow_empty_u64;
        let readonly = props.readonly;
        Callback::from(move |e: InputEvent| {
            if readonly {
                return;
            }
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                let raw = input.value().trim().to_string();
                if prefers_u64 {
                    match parse_unsigned_input(&raw, allow_empty_u64, min_u64, max_u64) {
                        Ok(value) => {
                            if let Some(cb) = onchange_u64.as_ref() {
                                cb.emit(value);
                            }
                        }
                        Err(error) => {
                            input.set_value(&u64_value.map(|value| value.to_string()).unwrap_or_default());
                            if let Some(cb) = on_invalid_u64.as_ref() {
                                cb.emit(error);
                            }
                        }
                    }
                    return;
                }

                if prefers_float {
                    match decide_float_input(&raw) {
                        FloatInputDecision::Emit(value) => {
                            if let Some(cb) = onchange_float.as_ref() {
                                cb.emit(value);
                            }
                        }
                        FloatInputDecision::Restore => {
                            input.set_value(
                                &float_value.map(|value| format_float_localized(value, 4, true)).unwrap_or_default(),
                            );
                        }
                    }
                } else {
                    match decide_i64_input(&raw, allow_empty_i64, allow_intermediate_i64, min_i64, max_i64) {
                        I64InputDecision::Emit(val) => onchange_int.emit(val),
                        I64InputDecision::Restore => {
                            input.set_value(&int_value.map(|value| value.to_string()).unwrap_or_default());
                        }
                        I64InputDecision::Intermediate => {}
                    }
                }
            }
        })
    };

    let handle_keydown = {
        let readonly = props.readonly;
        Callback::from(move |e: KeyboardEvent| {
            if readonly {
                return;
            }
            let key = e.key();
            let allowed = number_key_allowed(&key, e.ctrl_key(), e.meta_key());

            if !allowed {
                e.prevent_default();
                e.stop_propagation();
            }
        })
    };

    let on_blur = {
        let int_value = props.value;
        let min_i64 = props.min_i64;
        let max_i64 = props.max_i64;
        let allow_empty_i64 = props.allow_empty_i64;
        let allow_intermediate_i64 = props.allow_intermediate_i64;
        let readonly = props.readonly;
        Callback::from(move |e: FocusEvent| {
            if readonly || prefers_float || prefers_u64 {
                return;
            }
            if let Some(input) = e.target_dyn_into::<HtmlInputElement>() {
                if blur_restores_intermediate(&input.value(), allow_empty_i64, allow_intermediate_i64, min_i64, max_i64)
                {
                    input.set_value(&int_value.map(|value| value.to_string()).unwrap_or_default());
                }
            }
        })
    };

    html! {
        <FieldWrapper label={props.label.clone()} field_id={resolved_field_id.clone()} hint_key={props.hint_key.clone()}>
            <input
                id={resolved_field_id}
                ref={input_ref.clone()}
                type="text"
                inputmode={number_input_mode(prefers_float, prefers_u64, props.min_i64)}
                name={props.name.clone()}
                placeholder={props.placeholder.clone()}
                readonly={props.readonly}
                onkeydown={handle_keydown.clone()}
                oninput={on_input.clone()}
                onblur={on_blur}
            />
        </FieldWrapper>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unsigned_input_handles_empty_values() {
        assert_eq!(parse_unsigned_input("", true, None, None), Ok(None));
        assert_eq!(parse_unsigned_input("", false, None, None), Err(UnsignedInputError::SyntaxOrOverflow));
    }

    #[test]
    fn modified_shortcut_keys_pass_the_number_filter() {
        assert!(number_key_allowed("a", true, false), "ctrl+a selects all");
        assert!(number_key_allowed("v", true, false), "ctrl+v pastes");
        assert!(number_key_allowed("v", false, true), "cmd+v pastes");
        assert!(number_key_allowed("c", false, true), "cmd+c copies");
        assert!(!number_key_allowed("a", false, false), "a bare letter stays blocked");
        assert!(!number_key_allowed("v", false, false), "a bare v stays blocked");
        assert!(number_key_allowed("5", false, false));
        assert!(number_key_allowed("Backspace", false, false));
    }

    #[test]
    fn soft_keyboard_keys_pass_the_number_filter() {
        // The key is unknown at keydown, so only the input handler can judge the text.
        assert!(number_key_allowed("Unidentified", false, false));
        assert!(number_key_allowed("Process", false, false));
    }

    #[test]
    fn fields_that_cannot_be_negative_ask_for_the_digit_keyboard() {
        assert_eq!(number_input_mode(false, true, None), Some("numeric"));
        assert_eq!(number_input_mode(false, false, Some(0)), Some("numeric"));
        assert_eq!(number_input_mode(false, false, Some(1)), Some("numeric"));
        assert_eq!(number_input_mode(false, false, Some(-1)), None);
        assert_eq!(number_input_mode(false, false, None), None);
        assert_eq!(number_input_mode(true, false, Some(0)), None);
    }

    #[test]
    fn parse_unsigned_input_accepts_u64_max() {
        assert_eq!(parse_unsigned_input("18446744073709551615", false, None, None), Ok(Some(u64::MAX)));
    }

    #[test]
    fn parse_unsigned_input_rejects_invalid_or_overflowing_values() {
        assert_eq!(
            parse_unsigned_input("18446744073709551616", false, None, None),
            Err(UnsignedInputError::SyntaxOrOverflow)
        );
        assert_eq!(parse_unsigned_input("-1", false, None, None), Err(UnsignedInputError::SyntaxOrOverflow));
        assert_eq!(parse_unsigned_input("1.5", true, None, None), Err(UnsignedInputError::SyntaxOrOverflow));
    }

    #[test]
    fn decide_i64_input_emits_intermediate_values_when_empty_is_allowed() {
        // Typing towards a value in range passes through out-of-range
        // intermediates; the caller validates the final value.
        assert_eq!(decide_i64_input("19", true, true, Some(64), Some(320)), I64InputDecision::Emit(Some(19)));
        assert_eq!(decide_i64_input("321", true, true, Some(64), Some(320)), I64InputDecision::Emit(Some(321)));
        assert_eq!(decide_i64_input("2", true, true, Some(1), None), I64InputDecision::Emit(Some(2)));
        assert_eq!(decide_i64_input("", true, true, Some(1), None), I64InputDecision::Emit(None));
        // Without the opt-in the range still restores the old value.
        assert_eq!(decide_i64_input("19", false, false, Some(64), Some(320)), I64InputDecision::Restore);
    }

    #[test]
    fn decide_i64_input_keeps_lone_minus_as_intermediate_when_negative_values_are_allowed() {
        let i8_min = Some(i64::from(i8::MIN));
        let i8_max = Some(i64::from(i8::MAX));
        let i16_min = Some(i64::from(i16::MIN));
        let i16_max = Some(i64::from(i16::MAX));
        // Typing -5 into an i8/i16 priority at 0 starts with a lone minus:
        // it must stay in the field so the next digit can complete it.
        assert_eq!(decide_i64_input("-", false, false, i8_min, i8_max), I64InputDecision::Intermediate);
        assert_eq!(decide_i64_input("-", true, false, i16_min, i16_max), I64InputDecision::Intermediate);
        assert_eq!(decide_i64_input("-", true, true, i8_min, i8_max), I64InputDecision::Intermediate);
        assert_eq!(decide_i64_input("-", true, false, None, None), I64InputDecision::Intermediate);
        assert_eq!(decide_i64_input("-5", false, false, i8_min, i8_max), I64InputDecision::Emit(Some(-5)));
        // A field that cannot go negative still restores right away.
        assert_eq!(decide_i64_input("-", true, false, Some(0), Some(255)), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("--", true, false, i8_min, i8_max), I64InputDecision::Restore);
    }

    #[test]
    fn blur_restores_a_lone_minus_that_never_emitted() {
        let i8_min = Some(i64::from(i8::MIN));
        let i8_max = Some(i64::from(i8::MAX));
        // A lone minus stays in the field while typing, but on blur the
        // saved value must come back: the model never received it.
        assert!(blur_restores_intermediate("-", false, false, i8_min, i8_max));
        assert!(blur_restores_intermediate("-", true, true, i8_min, i8_max));
        assert!(!blur_restores_intermediate("-5", false, false, i8_min, i8_max), "an emitted value stays");
        assert!(!blur_restores_intermediate("3", false, false, i8_min, i8_max));
        assert!(!blur_restores_intermediate("-", true, false, Some(0), Some(255)), "already restored while typing");
    }

    #[test]
    fn parse_unsigned_input_enforces_inclusive_range() {
        assert_eq!(parse_unsigned_input("9", false, Some(10), None), Err(UnsignedInputError::Range));
        assert_eq!(parse_unsigned_input("101", false, None, Some(100)), Err(UnsignedInputError::Range));
        assert_eq!(parse_unsigned_input("10", false, Some(10), Some(10)), Ok(Some(10)));
    }

    #[test]
    fn decide_i64_input_decision_logic() {
        let min = Some(0);
        let max = Some(i64::from(u32::MAX));

        // When allow_empty is true, empty input emits None instead of restoring
        assert_eq!(decide_i64_input("", true, false, min, max), I64InputDecision::Emit(None));
        assert_eq!(decide_i64_input("   ", true, false, min, max), I64InputDecision::Emit(None));

        // When allow_empty is false, empty input with bounds restores
        assert_eq!(decide_i64_input("", false, false, min, max), I64InputDecision::Restore);

        // Valid values within bounds emit value
        assert_eq!(decide_i64_input("0", true, false, min, max), I64InputDecision::Emit(Some(0)));
        assert_eq!(decide_i64_input("42", true, false, min, max), I64InputDecision::Emit(Some(42)));
        assert_eq!(
            decide_i64_input(&u32::MAX.to_string(), true, false, min, max),
            I64InputDecision::Emit(Some(i64::from(u32::MAX)))
        );

        // Rejected values (negative, overflow, non-number) restore saved value
        assert_eq!(decide_i64_input("-1", true, false, min, max), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("4294967296", true, false, min, max), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("abc", true, false, min, max), I64InputDecision::Restore);

        // Without bounds, empty emits None
        assert_eq!(decide_i64_input("", false, false, None, None), I64InputDecision::Emit(None));

        // Pasted invalid text is not an intentional empty value: it
        // restores instead of emitting None.
        assert_eq!(decide_i64_input("abc", false, false, None, None), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("12a3", true, true, None, None), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("abc", true, true, Some(1), None), I64InputDecision::Restore);
    }

    #[test]
    fn an_unsigned_lifetime_field_restores_empty_and_negative_input() {
        // The signing lifetime field passes min 0 without an empty allowance:
        // empty and negative text restores the saved value instead of staying.
        assert_eq!(decide_i64_input("", false, false, Some(0), None), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("-5", false, false, Some(0), None), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("-", false, false, Some(0), None), I64InputDecision::Restore);
        assert_eq!(decide_i64_input("120", false, false, Some(0), None), I64InputDecision::Emit(Some(120)));
    }

    #[test]
    fn decide_float_input_rejects_scientific_notation_and_letters() {
        // Scientific notation must not collapse to its digits.
        assert_eq!(decide_float_input("1e2"), FloatInputDecision::Restore);
        assert_eq!(decide_float_input("1E2"), FloatInputDecision::Restore);
        assert_eq!(decide_float_input("abc"), FloatInputDecision::Restore);
        assert_eq!(decide_float_input("1.5x"), FloatInputDecision::Restore);
        assert_eq!(decide_float_input("--1"), FloatInputDecision::Restore);
        // Grouping-only text passes the character check but parses to
        // nothing: it must restore, never emit an intentional clear.
        assert_eq!(decide_float_input("_"), FloatInputDecision::Restore);
        assert_eq!(decide_float_input("-_"), FloatInputDecision::Restore);
        // Localized values and a lone sign keep their behavior.
        assert_eq!(decide_float_input("1_000,23"), FloatInputDecision::Emit(Some(1000.23)));
        assert_eq!(decide_float_input("-5,5"), FloatInputDecision::Emit(Some(-5.5)));
        assert_eq!(decide_float_input("5"), FloatInputDecision::Emit(Some(5.0)));
        assert_eq!(decide_float_input("-"), FloatInputDecision::Emit(None));
        assert_eq!(decide_float_input(""), FloatInputDecision::Emit(None));
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod browser_tests {
    use super::*;
    use gloo_timers::future::TimeoutFuture;
    use std::{cell::RefCell, rc::Rc};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
    use web_sys::{Element, Event, HtmlInputElement};
    use yew::{AppHandle, Renderer};

    wasm_bindgen_test_configure!(run_in_browser);

    async fn settle_render() {
        TimeoutFuture::new(0).await;
        TimeoutFuture::new(0).await;
    }

    async fn render_input(
        props: NumberInputProps,
    ) -> Result<(Element, HtmlInputElement, AppHandle<NumberInput>), wasm_bindgen::JsValue> {
        let document = gloo_utils::document();
        let body = document.body().ok_or_else(|| wasm_bindgen::JsValue::from_str("test document has no body"))?;
        let root = document.create_element("div")?;
        body.append_child(&root)?;
        let handle = Renderer::<NumberInput>::with_root_and_props(root.clone(), props).render();
        settle_render().await;
        let input = root
            .query_selector("input")?
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("number input was not rendered"))?
            .dyn_into::<HtmlInputElement>()
            .map_err(|_| wasm_bindgen::JsValue::from_str("number input has the wrong element type"))?;
        Ok((root, input, handle))
    }

    fn dispatch_input(input: &HtmlInputElement, value: &str) -> Result<(), wasm_bindgen::JsValue> {
        input.set_value(value);
        input.dispatch_event(&Event::new("input")?)?;
        Ok(())
    }

    fn unsigned_props(
        value: u64,
        max: Option<u64>,
        on_change: Callback<Option<u64>>,
        on_invalid: Callback<UnsignedInputError>,
    ) -> NumberInputProps {
        NumberInputProps {
            name: "unsigned-test".to_string(),
            field_id: None,
            label: None,
            hint_key: None,
            readonly: false,
            value: None,
            float_value: None,
            on_change: Callback::noop(),
            on_change_float: None,
            placeholder: String::new(),
            min_i64: None,
            max_i64: None,
            allow_empty_i64: false,
            u64_value: Some(value),
            on_change_u64: Some(on_change),
            min_u64: None,
            max_u64: max,
            allow_empty_u64: false,
            on_invalid_u64: Some(on_invalid),
        }
    }

    fn bounded_signed_props(value: i64, on_change: Callback<Option<i64>>) -> NumberInputProps {
        NumberInputProps {
            name: "bounded-signed-test".to_string(),
            field_id: None,
            label: None,
            hint_key: None,
            readonly: false,
            value: Some(value),
            float_value: None,
            on_change,
            on_change_float: None,
            placeholder: String::new(),
            min_i64: Some(i64::from(i8::MIN)),
            max_i64: Some(i64::from(i8::MAX)),
            allow_empty_i64: false,
            u64_value: None,
            on_change_u64: None,
            min_u64: None,
            max_u64: None,
            allow_empty_u64: false,
            on_invalid_u64: None,
        }
    }

    #[wasm_bindgen_test(async)]
    async fn bounded_signed_mode_accepts_inclusive_min_and_max() -> Result<(), wasm_bindgen::JsValue> {
        let emitted = Rc::new(RefCell::new(Vec::new()));
        let props = bounded_signed_props(7, {
            let emitted = Rc::clone(&emitted);
            Callback::from(move |value| emitted.borrow_mut().push(value))
        });
        let (root, input, handle) = render_input(props).await?;

        dispatch_input(&input, "-128")?;
        dispatch_input(&input, "127")?;

        assert_eq!(&*emitted.borrow(), &[Some(-128), Some(127)]);
        handle.destroy();
        root.remove();
        Ok(())
    }

    #[wasm_bindgen_test(async)]
    async fn bounded_signed_mode_rolls_back_clear_range_and_overflow_without_emitting(
    ) -> Result<(), wasm_bindgen::JsValue> {
        for raw in ["", "-129", "128", "9223372036854775808"] {
            let emitted = Rc::new(RefCell::new(Vec::new()));
            let props = bounded_signed_props(7, {
                let emitted = Rc::clone(&emitted);
                Callback::from(move |value| emitted.borrow_mut().push(value))
            });
            let (root, input, handle) = render_input(props).await?;

            dispatch_input(&input, raw)?;

            assert_eq!(input.value(), "7");
            assert!(emitted.borrow().is_empty());
            handle.destroy();
            root.remove();
        }
        Ok(())
    }

    #[wasm_bindgen_test(async)]
    async fn unsigned_mode_emits_u64_max() -> Result<(), wasm_bindgen::JsValue> {
        let emitted = Rc::new(RefCell::new(Vec::new()));
        let props = unsigned_props(
            0,
            None,
            {
                let emitted = Rc::clone(&emitted);
                Callback::from(move |value| emitted.borrow_mut().push(value))
            },
            Callback::noop(),
        );
        let (root, input, handle) = render_input(props).await?;

        dispatch_input(&input, "18446744073709551615")?;

        assert_eq!(&*emitted.borrow(), &[Some(u64::MAX)]);
        handle.destroy();
        root.remove();
        Ok(())
    }

    #[wasm_bindgen_test(async)]
    async fn unsigned_mode_rolls_back_invalid_values_without_emitting() -> Result<(), wasm_bindgen::JsValue> {
        for (raw, max, error) in [
            ("18446744073709551616", None, UnsignedInputError::SyntaxOrOverflow),
            ("-1", None, UnsignedInputError::SyntaxOrOverflow),
            ("101", Some(100), UnsignedInputError::Range),
        ] {
            let emitted = Rc::new(RefCell::new(Vec::new()));
            let invalid = Rc::new(RefCell::new(Vec::new()));
            let props = unsigned_props(
                50,
                max,
                {
                    let emitted = Rc::clone(&emitted);
                    Callback::from(move |value| emitted.borrow_mut().push(value))
                },
                {
                    let invalid = Rc::clone(&invalid);
                    Callback::from(move |kind| invalid.borrow_mut().push(kind))
                },
            );
            let (root, input, handle) = render_input(props).await?;

            dispatch_input(&input, raw)?;

            assert_eq!(input.value(), "50");
            assert!(emitted.borrow().is_empty());
            assert_eq!(&*invalid.borrow(), &[error]);
            handle.destroy();
            root.remove();
        }
        Ok(())
    }

    #[wasm_bindgen_test(async)]
    async fn unsigned_mode_rejects_values_above_wasm_usize_max_without_dispatch() -> Result<(), wasm_bindgen::JsValue> {
        let dispatched = Rc::new(RefCell::new(Vec::<usize>::new()));
        let props = unsigned_props(
            7,
            Some(usize::MAX as u64),
            {
                let dispatched = Rc::clone(&dispatched);
                Callback::from(move |value: Option<u64>| {
                    if let Some(value) = value.and_then(|value| usize::try_from(value).ok()) {
                        dispatched.borrow_mut().push(value);
                    }
                })
            },
            Callback::noop(),
        );
        let (root, input, handle) = render_input(props).await?;

        let above_usize_max = (usize::MAX as u64) + 1;
        assert!(usize::try_from(above_usize_max).is_err());
        dispatch_input(&input, &above_usize_max.to_string())?;

        assert_eq!(input.value(), "7");
        assert!(dispatched.borrow().is_empty());
        handle.destroy();
        root.remove();
        Ok(())
    }
}
