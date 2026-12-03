//! Reusable determinate and indeterminate progress indicator with optional step list.

use crate::app::components::AppIcon;
use yew::{classes, component, html, Classes, Html, Properties};

/// Visual tone for [`ProgressIndicator`].
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgressVariant {
    #[default]
    Primary,
    Success,
    Warning,
    Danger,
}

impl ProgressVariant {
    const fn modifier(self) -> &'static str {
        match self {
            Self::Primary => "tp__progress--primary",
            Self::Success => "tp__progress--success",
            Self::Warning => "tp__progress--warning",
            Self::Danger => "tp__progress--danger",
        }
    }
}

/// Size preset for [`ProgressIndicator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgressSize {
    Small,
    #[default]
    Medium,
}

impl ProgressSize {
    const fn modifier(self) -> &'static str {
        match self {
            Self::Small => "tp__progress--small",
            Self::Medium => "tp__progress--medium",
        }
    }
}

/// State of a single step inside [`ProgressIndicator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgressStepState {
    #[default]
    Pending,
    Active,
    Completed,
    Error,
}

impl ProgressStepState {
    const fn modifier(self) -> &'static str {
        match self {
            Self::Pending => "tp__progress__step--pending",
            Self::Active => "tp__progress__step--active",
            Self::Completed => "tp__progress__step--completed",
            Self::Error => "tp__progress__step--error",
        }
    }
}

/// One ordered step displayed beneath the progress bar when `steps` is non-empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressStep {
    pub id: String,
    pub label: String,
    pub state: ProgressStepState,
}

impl ProgressStep {
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>, state: ProgressStepState) -> Self {
        Self { id: id.into(), label: label.into(), state }
    }
}

/// Clamps `value` against `max` into `[0.0, 1.0]`, or `None` when indeterminate.
#[must_use]
pub fn progress_ratio(value: Option<f64>, max: f64) -> Option<f64> {
    let val = value?;
    if !max.is_finite() || max <= 0.0 || !val.is_finite() {
        return Some(0.0);
    }
    Some((val / max).clamp(0.0, 1.0))
}

/// Returns the rounded percentage `[0, 100]` for a determinate progress value, or `None`.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn progress_percent(value: Option<f64>, max: f64) -> Option<u8> {
    progress_ratio(value, max).map(|ratio| (ratio * 100.0).round().clamp(0.0, 100.0) as u8)
}

#[derive(Properties, Clone, PartialEq)]
pub struct ProgressIndicatorProps {
    /// Current value for determinate progress (`None` renders an indeterminate bar).
    #[prop_or_default]
    pub value: Option<f64>,
    /// Maximum value for determinate progress (defaults to `100.0`).
    #[prop_or(100.0)]
    pub max: f64,
    /// Primary status label shown above the bar.
    #[prop_or_default]
    pub label: Option<String>,
    /// Secondary detail line (for example transferred bytes or current item).
    #[prop_or_default]
    pub detail: Option<String>,
    /// Whether to show the rounded percentage next to `label` in determinate mode.
    #[prop_or(true)]
    pub show_percentage: bool,
    /// Optional ordered steps shown below the bar.
    #[prop_or_default]
    pub steps: Vec<ProgressStep>,
    /// Visual tone of the fill bar.
    #[prop_or_default]
    pub variant: ProgressVariant,
    /// Size preset (`Medium` for dialogs/panels, `Small` for compact cards/rows).
    #[prop_or_default]
    pub size: ProgressSize,
    /// Accessible label for `role="progressbar"` (falls back to `label`).
    #[prop_or_default]
    pub aria_label: Option<String>,
    /// Additional CSS classes on the outer container.
    #[prop_or_default]
    pub class: Classes,
}

/// Reusable determinate/indeterminate progress bar with optional step list.
#[component]
pub fn ProgressIndicator(props: &ProgressIndicatorProps) -> Html {
    let ratio = progress_ratio(props.value, props.max);
    let percent = progress_percent(props.value, props.max);
    let is_indeterminate = ratio.is_none();
    let max_attr = if props.max.is_finite() && props.max > 0.0 { props.max } else { 100.0 };
    let valuenow = ratio.map(|r| format!("{:.2}", r * max_attr));
    let aria_label = props.aria_label.clone().or_else(|| props.label.clone());
    let percent_text = percent.filter(|_| props.show_percentage).map(|p| format!("{p}%"));

    let fill_style = ratio.map(|r| format!("width: {:.2}%;", r * 100.0));

    html! {
        <div class={classes!(
            "tp__progress",
            props.variant.modifier(),
            props.size.modifier(),
            is_indeterminate.then_some("tp__progress--indeterminate"),
            props.class.clone(),
        )}>
            if props.label.is_some() || percent_text.is_some() {
                <div class="tp__progress__header" role="status" aria-live="polite">
                    if let Some(label) = props.label.as_ref() {
                        <span class="tp__progress__label">
                            if is_indeterminate || percent.is_some_and(|p| p < 100) {
                                <span class="tp__progress__pulse" aria-hidden="true" />
                            }
                            { label.clone() }
                        </span>
                    }
                    if let Some(pct) = percent_text {
                        <span class="tp__progress__percent">{ pct }</span>
                    }
                </div>
            }
            <div
                class="tp__progress__track"
                role="progressbar"
                aria-valuemin="0"
                aria-valuemax={format!("{max_attr}")}
                aria-valuenow={valuenow}
                aria-label={aria_label}
            >
                <div
                    class={classes!("tp__progress__fill", is_indeterminate.then_some("tp__progress__fill--indeterminate"))}
                    style={fill_style}
                />
            </div>
            if let Some(detail) = props.detail.as_ref().filter(|d| !d.trim().is_empty()) {
                <div class="tp__progress__detail">{ detail.clone() }</div>
            }
            if !props.steps.is_empty() {
                <ol class="tp__progress__steps">
                    { for props.steps.iter().map(|step| {
                        let icon = match step.state {
                            ProgressStepState::Completed => html! {
                                <span class="tp__progress__step-icon" aria-hidden="true">
                                    <AppIcon name="Ok" />
                                </span>
                            },
                            ProgressStepState::Error => html! {
                                <span class="tp__progress__step-icon" aria-hidden="true">
                                    <AppIcon name="Warning" />
                                </span>
                            },
                            ProgressStepState::Active | ProgressStepState::Pending => html! {
                                <span class="tp__progress__step-dot" aria-hidden="true" />
                            },
                        };
                        html! {
                            <li
                                key={step.id.clone()}
                                class={classes!("tp__progress__step", step.state.modifier())}
                                aria-current={(step.state == ProgressStepState::Active).then_some("step")}
                            >
                                { icon }
                                <span class="tp__progress__step-label">{ step.label.clone() }</span>
                            </li>
                        }
                    }) }
                </ol>
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{progress_percent, progress_ratio};

    #[test]
    fn indeterminate_value_returns_none() {
        assert_eq!(progress_ratio(None, 100.0), None);
        assert_eq!(progress_percent(None, 100.0), None);
    }

    #[test]
    fn determinate_values_clamp_and_round_cleanly() {
        assert_eq!(progress_ratio(Some(0.0), 100.0), Some(0.0));
        assert_eq!(progress_percent(Some(0.0), 100.0), Some(0));

        assert_eq!(progress_ratio(Some(1.0), 100.0), Some(0.01));
        assert_eq!(progress_percent(Some(1.0), 100.0), Some(1));

        assert_eq!(progress_ratio(Some(50.0), 100.0), Some(0.5));
        assert_eq!(progress_percent(Some(50.0), 100.0), Some(50));

        assert_eq!(progress_ratio(Some(100.0), 100.0), Some(1.0));
        assert_eq!(progress_percent(Some(100.0), 100.0), Some(100));

        assert_eq!(progress_ratio(Some(150.0), 100.0), Some(1.0));
        assert_eq!(progress_percent(Some(150.0), 100.0), Some(100));

        assert_eq!(progress_ratio(Some(-10.0), 100.0), Some(0.0));
        assert_eq!(progress_percent(Some(-10.0), 100.0), Some(0));
    }

    #[test]
    fn non_positive_max_and_non_finite_values_guard_to_zero() {
        assert_eq!(progress_ratio(Some(50.0), 0.0), Some(0.0));
        assert_eq!(progress_percent(Some(50.0), 0.0), Some(0));

        assert_eq!(progress_ratio(Some(50.0), -5.0), Some(0.0));
        assert_eq!(progress_ratio(Some(f64::NAN), 100.0), Some(0.0));
        assert_eq!(progress_ratio(Some(f64::INFINITY), 100.0), Some(0.0));
        assert_eq!(progress_ratio(Some(10.0), f64::NAN), Some(0.0));
    }

    #[test]
    fn byte_totals_compute_expected_percentage() {
        assert_eq!(progress_percent(Some(768.0), 1024.0), Some(75));
    }
}
