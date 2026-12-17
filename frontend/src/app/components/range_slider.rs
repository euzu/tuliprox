use web_sys::HtmlInputElement;
use yew::prelude::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NormalizedRange {
    min: u8,
    max: u8,
    value: u8,
    fill_percent: u16,
}

fn normalize_range(min: u8, max: u8, value: u8) -> NormalizedRange {
    let (min, max) = if min <= max { (min, max) } else { (max, min) };
    let value = value.clamp(min, max);
    let span = u16::from(max - min);
    let fill_percent = (u16::from(value - min) * 100).checked_div(span).unwrap_or_default();
    NormalizedRange { min, max, value, fill_percent }
}

fn parse_slider_value(value: &str, min: u8, max: u8) -> Option<u8> {
    let parsed = value.parse::<i64>().ok()?;
    let bounded = parsed.clamp(i64::from(min), i64::from(max));
    u8::try_from(bounded).ok()
}

fn emit_slider_value<F>(disabled: bool, range: NormalizedRange, read_value: F, on_change: &Callback<u8>)
where
    F: FnOnce() -> String,
{
    if disabled {
        return;
    }
    if let Some(value) = parse_slider_value(&read_value(), range.min, range.max) {
        on_change.emit(value);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct NormalizedNumericRange {
    min: f64,
    max: f64,
    value: f64,
    fill_percent: f64,
}

fn normalize_numeric_range(min: f64, max: f64, value: f64) -> NormalizedNumericRange {
    let (min, max) = if min <= max { (min, max) } else { (max, min) };
    let value = if value.is_finite() { value.clamp(min, max) } else { min };
    let span = max - min;
    let fill_percent = if span > 0.0 && span.is_finite() { ((value - min) / span) * 100.0 } else { 0.0 };
    NormalizedNumericRange { min, max, value, fill_percent }
}

fn parse_numeric_slider_value(raw: &str, min: f64, max: f64, integer: bool) -> Option<f64> {
    let parsed = raw.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let clamped = parsed.clamp(min, max);
    Some(if integer { clamped.round() } else { clamped })
}

struct SliderRenderSpec<'a> {
    name: AttrValue,
    field_id: Option<String>,
    min: String,
    max: String,
    step: String,
    value: String,
    fill_css: String,
    disabled: bool,
    aria_label: Option<String>,
    aria_valuetext: Option<String>,
    oninput: Callback<InputEvent>,
    onchange: Callback<Event>,
    on_value_blur: &'a Callback<FocusEvent>,
}

fn render_range_slider_inputs(spec: SliderRenderSpec<'_>) -> Html {
    let value_label = format!("{} value", spec.name.as_str());
    let disabled = spec.disabled;
    html! {
        <div class={classes!("tp__range-slider", disabled.then_some("tp__range-slider--disabled"))}>
            <input
                class="tp__range-slider__range"
                id={spec.field_id}
                type="range"
                name={spec.name}
                min={spec.min.clone()}
                max={spec.max.clone()}
                step={spec.step.clone()}
                value={spec.value.clone()}
                style={spec.fill_css}
                disabled={disabled}
                aria-readonly={disabled.to_string()}
                aria-label={spec.aria_label.clone()}
                aria-valuetext={spec.aria_valuetext.clone()}
                oninput={spec.oninput.clone()}
                onchange={spec.onchange.clone()}
            />
            <input
                class="tp__range-slider__value"
                type="number"
                min={spec.min}
                max={spec.max}
                step={spec.step}
                value={spec.value}
                disabled={disabled}
                aria-label={value_label}
                aria-readonly={disabled.to_string()}
                oninput={spec.oninput}
                onchange={spec.onchange}
                onblur={spec.on_value_blur.clone()}
            />
        </div>
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct RangeSliderProps {
    pub name: AttrValue,
    pub value: u8,
    #[prop_or(0)]
    pub min: u8,
    #[prop_or(100)]
    pub max: u8,
    #[prop_or(false)]
    pub disabled: bool,
    #[prop_or_default]
    pub aria_label: Option<String>,
    #[prop_or_default]
    pub aria_valuetext: Option<String>,
    pub on_change: Callback<u8>,
}

/// Neutral bounded range input with an editable numeric value and visual fill level.
#[component]
pub fn RangeSlider(props: &RangeSliderProps) -> Html {
    let range = normalize_range(props.min, props.max, props.value);
    let value = range.value.to_string();
    let slider_style = format!("--tp-range-slider-fill: {}%;", range.fill_percent);
    let disabled = props.disabled;
    let on_change = props.on_change.clone();
    let oninput = Callback::from(move |event: InputEvent| {
        emit_slider_value(
            disabled,
            range,
            || {
                let input: HtmlInputElement = event.target_unchecked_into();
                input.value()
            },
            &on_change,
        );
    });
    let on_value_blur = {
        let value = value.clone();
        Callback::from(move |event: FocusEvent| {
            let input: HtmlInputElement = event.target_unchecked_into();
            input.set_value(&value);
        })
    };

    render_range_slider_inputs(SliderRenderSpec {
        name: props.name.clone(),
        field_id: None,
        min: range.min.to_string(),
        max: range.max.to_string(),
        step: "1".to_owned(),
        value,
        fill_css: slider_style,
        disabled,
        aria_label: props.aria_label.clone(),
        aria_valuetext: props.aria_valuetext.clone(),
        oninput,
        onchange: Callback::from(|_: Event| {}),
        on_value_blur: &on_value_blur,
    })
}

#[derive(Properties, Clone, PartialEq)]
pub struct NumericRangeSliderProps {
    pub name: AttrValue,
    #[prop_or_default]
    pub field_id: Option<String>,
    pub value: f64,
    pub min: f64,
    pub max: f64,
    #[prop_or_default]
    pub step: Option<f64>,
    #[prop_or(false)]
    pub integer: bool,
    #[prop_or(false)]
    pub disabled: bool,
    #[prop_or_default]
    pub aria_label: Option<String>,
    #[prop_or_default]
    pub aria_valuetext: Option<String>,
    pub on_change: Callback<f64>,
    /// Preview callback for `input` events. With a preview wired,
    /// `input` emits only there and `on_change` fires on the
    /// `change` event (for a dragged range, on release). Without
    /// one, `input` emits `on_change` live as before.
    #[prop_or_default]
    pub on_input: Option<Callback<f64>>,
}

/// Bounded floating-point or integer range input with an editable numeric box and visual fill level.
#[component]
pub fn NumericRangeSlider(props: &NumericRangeSliderProps) -> Html {
    let range = normalize_numeric_range(props.min, props.max, props.value);
    let value = if props.integer { format!("{}", range.value.round() as i64) } else { format!("{}", range.value) };
    let slider_style = format!("--tp-range-slider-fill: {:.2}%;", range.fill_percent);
    let disabled = props.disabled;
    let integer = props.integer;
    let on_change = props.on_change.clone();
    let preview = props.on_input.clone();
    let oninput = {
        let preview = preview.clone();
        let on_change = on_change.clone();
        Callback::from(move |event: InputEvent| {
            if disabled {
                return;
            }
            let input: HtmlInputElement = event.target_unchecked_into();
            if let Some(parsed) = parse_numeric_slider_value(&input.value(), range.min, range.max, integer) {
                match &preview {
                    Some(preview) => preview.emit(parsed),
                    None => on_change.emit(parsed),
                }
            }
        })
    };
    let onchange = {
        let on_change = on_change.clone();
        Callback::from(move |event: Event| {
            if disabled || preview.is_none() {
                return;
            }
            let input: HtmlInputElement = event.target_unchecked_into();
            if let Some(parsed) = parse_numeric_slider_value(&input.value(), range.min, range.max, integer) {
                on_change.emit(parsed);
            }
        })
    };
    let on_value_blur = {
        let value = value.clone();
        Callback::from(move |event: FocusEvent| {
            let input: HtmlInputElement = event.target_unchecked_into();
            input.set_value(&value);
        })
    };
    let step = match props.step {
        Some(step) if step > 0.0 => step.to_string(),
        _ if props.integer => "1".to_owned(),
        _ => "any".to_owned(),
    };

    render_range_slider_inputs(SliderRenderSpec {
        name: props.name.clone(),
        field_id: props.field_id.clone(),
        min: range.min.to_string(),
        max: range.max.to_string(),
        step,
        value,
        fill_css: slider_style,
        disabled,
        aria_label: props.aria_label.clone(),
        aria_valuetext: props.aria_valuetext.clone(),
        oninput,
        onchange,
        on_value_blur: &on_value_blur,
    })
}

#[cfg(test)]
mod tests {
    use super::{emit_slider_value, normalize_range, parse_slider_value, NormalizedRange};
    use std::{cell::Cell, rc::Rc};
    use yew::Callback;

    #[test]
    fn range_normalization_clamps_values_and_calculates_fill() {
        let cases = [
            (0, 100, 90, NormalizedRange { min: 0, max: 100, value: 90, fill_percent: 90 }),
            (0, 100, 101, NormalizedRange { min: 0, max: 100, value: 100, fill_percent: 100 }),
            (20, 60, 10, NormalizedRange { min: 20, max: 60, value: 20, fill_percent: 0 }),
            (20, 60, 40, NormalizedRange { min: 20, max: 60, value: 40, fill_percent: 50 }),
            (50, 50, 50, NormalizedRange { min: 50, max: 50, value: 50, fill_percent: 0 }),
            (100, 0, 25, NormalizedRange { min: 0, max: 100, value: 25, fill_percent: 25 }),
        ];

        for (min, max, value, expected) in cases {
            assert_eq!(normalize_range(min, max, value), expected);
        }
    }

    #[test]
    fn parsed_values_are_bounded_to_the_normalized_range() {
        assert_eq!(parse_slider_value("101", 0, 100), Some(100));
        assert_eq!(parse_slider_value("-1", 0, 100), Some(0));
        assert_eq!(parse_slider_value("42", 20, 60), Some(42));
        assert_eq!(parse_slider_value("", 0, 100), None);
        assert_eq!(parse_slider_value("invalid", 0, 100), None);
    }

    #[test]
    fn range_slider_controls_emit_direct_and_bounded_values_only_while_active() {
        let emitted = Rc::new(Cell::new(None));
        let captured = Rc::clone(&emitted);
        let callback = Callback::from(move |value| captured.set(Some(value)));
        let range = normalize_range(0, 100, 0);

        emit_slider_value(false, range, || "42".to_string(), &callback);
        assert_eq!(emitted.get(), Some(42));

        emit_slider_value(false, range, || "101".to_string(), &callback);
        assert_eq!(emitted.get(), Some(100));

        emitted.set(None);
        emit_slider_value(false, range, String::new, &callback);
        assert_eq!(emitted.get(), None);

        emitted.set(None);
        emit_slider_value(true, range, || panic!("disabled slider must not read the event value"), &callback);
        assert_eq!(emitted.get(), None);
    }

    #[test]
    fn numeric_range_normalization_and_parsing_respect_bounds_and_integer_mode() {
        let range = super::normalize_numeric_range(10.0, 2.0, 6.0);
        assert_eq!(range.min, 2.0);
        assert_eq!(range.max, 10.0);
        assert_eq!(range.value, 6.0);
        assert!((range.fill_percent - 50.0).abs() < f64::EPSILON);

        assert_eq!(super::parse_numeric_slider_value("5.6", 0.0, 10.0, true), Some(6.0));
        assert_eq!(super::parse_numeric_slider_value("12.5", 0.0, 10.0, false), Some(10.0));
        assert_eq!(super::parse_numeric_slider_value("NaN", 0.0, 10.0, false), None);
    }
}
