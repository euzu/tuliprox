use crate::{
    app::components::{
        input::Input, selection_first, selection_parse_first, Card, DropDownOption, DropDownSelection, FilterInput,
        IconButton, Select, TextButton, TitledCard,
    },
    config_field_child,
    i18n::{use_translation, YewI18n},
};
use shared::model::{
    ByteSize, ClipConditionDto, ClipContentLengthDto, ClipDetectionRuleDto, ClipHeaderConditionDto, ClipPayload,
};
use std::rc::Rc;
use strum::IntoEnumIterator;
use web_sys::MouseEvent;
use yew::{component, html, Callback, Html, Properties};

const LABEL_CLIP_DETECTION_RULE: &str = "LABEL.CLIP_DETECTION_RULE";
const LABEL_ADD_CLIP_RULE: &str = "LABEL.ADD_CLIP_RULE";
const LABEL_REMOVE_CLIP_RULE: &str = "LABEL.REMOVE_CLIP_RULE";
const LABEL_NO_CLIP_RULES: &str = "LABEL.NO_CLIP_RULES";
const LABEL_FILTER: &str = "LABEL.FILTER";
const LABEL_CONDITIONS: &str = "LABEL.CONDITIONS";
const LABEL_ADD_CONDITION: &str = "LABEL.ADD_CONDITION";
const LABEL_REMOVE_CONDITION: &str = "LABEL.REMOVE_CONDITION";
const LABEL_CONDITION_TYPE: &str = "LABEL.CONDITION_TYPE";
const LABEL_CLIP_CONTENT_LENGTH: &str = "LABEL.CLIP_CONTENT_LENGTH";
const LABEL_CLIP_HEADER: &str = "LABEL.CLIP_HEADER";
const LABEL_CLIP_PAYLOAD: &str = "LABEL.CLIP_PAYLOAD";
const LABEL_MIN_SIZE: &str = "LABEL.MIN_SIZE";
const LABEL_MAX_SIZE: &str = "LABEL.MAX_SIZE";
const LABEL_HEADER_NAME: &str = "LABEL.HEADER_NAME";
const LABEL_HEADER_VALUE: &str = "LABEL.HEADER_VALUE";
const LABEL_HEADER_MATCH_MODE: &str = "LABEL.HEADER_MATCH_MODE";
const LABEL_HEADER_MATCH_VALUE: &str = "LABEL.HEADER_MATCH_VALUE";
const LABEL_HEADER_MATCH_REGEX: &str = "LABEL.HEADER_MATCH_REGEX";
const LABEL_HEADER_MATCH_PRESENT: &str = "LABEL.HEADER_MATCH_PRESENT";
const LABEL_REGEX: &str = "LABEL.REGEX";
const LABEL_PRESENT: &str = "LABEL.PRESENT";
const LABEL_ABSENT: &str = "LABEL.ABSENT";
const LABEL_CLIP_PAYLOAD_TS: &str = "LABEL.CLIP_PAYLOAD_TS";
const LABEL_CLIP_PAYLOAD_HLS: &str = "LABEL.CLIP_PAYLOAD_HLS";
const LABEL_CLIP_PAYLOAD_OTHER: &str = "LABEL.CLIP_PAYLOAD_OTHER";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConditionKind {
    ContentLength,
    Header,
    Payload,
}

impl ConditionKind {
    const fn id(self) -> &'static str {
        match self {
            Self::ContentLength => "content_length",
            Self::Header => "header",
            Self::Payload => "payload",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        match id {
            "content_length" => Some(Self::ContentLength),
            "header" => Some(Self::Header),
            "payload" => Some(Self::Payload),
            _ => None,
        }
    }

    const fn label_key(self) -> &'static str {
        match self {
            Self::ContentLength => LABEL_CLIP_CONTENT_LENGTH,
            Self::Header => LABEL_CLIP_HEADER,
            Self::Payload => LABEL_CLIP_PAYLOAD,
        }
    }

    fn from_condition(condition: &ClipConditionDto) -> Self {
        match condition {
            ClipConditionDto::ContentLength(_) => Self::ContentLength,
            ClipConditionDto::Header(_) => Self::Header,
            ClipConditionDto::Payload(_) => Self::Payload,
        }
    }

    fn default_condition(self) -> ClipConditionDto {
        match self {
            Self::ContentLength => ClipConditionDto::ContentLength(ClipContentLengthDto {
                min: None,
                max: Some(ByteSize::new("64MB")),
                t_min: None,
                t_max: None,
            }),
            Self::Header => ClipConditionDto::Header(ClipHeaderConditionDto {
                name: String::new(),
                value: Some(String::new()),
                regex: None,
                present: None,
                t_regex: None,
            }),
            Self::Payload => ClipConditionDto::Payload(ClipPayload::Ts),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderMatchMode {
    Value,
    Regex,
    Present,
}

impl HeaderMatchMode {
    const fn id(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Regex => "regex",
            Self::Present => "present",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        match id {
            "value" => Some(Self::Value),
            "regex" => Some(Self::Regex),
            "present" => Some(Self::Present),
            _ => None,
        }
    }

    const fn label_key(self) -> &'static str {
        match self {
            Self::Value => LABEL_HEADER_MATCH_VALUE,
            Self::Regex => LABEL_HEADER_MATCH_REGEX,
            Self::Present => LABEL_HEADER_MATCH_PRESENT,
        }
    }

    fn from_header(hdr: &ClipHeaderConditionDto) -> Self {
        if hdr.regex.is_some() {
            Self::Regex
        } else if hdr.present.is_some() {
            Self::Present
        } else {
            Self::Value
        }
    }
}

fn default_rule() -> ClipDetectionRuleDto {
    ClipDetectionRuleDto {
        filter: None,
        conditions: vec![ConditionKind::ContentLength.default_condition(), ConditionKind::Payload.default_condition()],
        t_filter: None,
    }
}

fn condition_kind_options(selected: ConditionKind, translate: &YewI18n) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        [ConditionKind::ContentLength, ConditionKind::Header, ConditionKind::Payload]
            .into_iter()
            .map(|kind| {
                let label = translate.t(kind.label_key());
                DropDownOption::new(kind.id(), html! { {label} }, kind == selected)
            })
            .collect(),
    )
}

fn header_mode_options(selected: HeaderMatchMode, translate: &YewI18n) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        [HeaderMatchMode::Value, HeaderMatchMode::Regex, HeaderMatchMode::Present]
            .into_iter()
            .map(|mode| {
                let label = translate.t(mode.label_key());
                DropDownOption::new(mode.id(), html! { {label} }, mode == selected)
            })
            .collect(),
    )
}

fn present_options(present: bool, translate: &YewI18n) -> Rc<Vec<DropDownOption>> {
    Rc::new(vec![
        DropDownOption::new("true", html! { {translate.t(LABEL_PRESENT)} }, present),
        DropDownOption::new("false", html! { {translate.t(LABEL_ABSENT)} }, !present),
    ])
}

fn payload_label_key(payload: ClipPayload) -> &'static str {
    match payload {
        ClipPayload::Ts => LABEL_CLIP_PAYLOAD_TS,
        ClipPayload::Hls => LABEL_CLIP_PAYLOAD_HLS,
        ClipPayload::Other => LABEL_CLIP_PAYLOAD_OTHER,
    }
}

fn payload_options(selected: ClipPayload, translate: &YewI18n) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        ClipPayload::iter()
            .map(|payload| {
                let id = payload.to_string();
                let label = translate.t(payload_label_key(payload));
                DropDownOption::new(&id, html! { {label} }, payload == selected)
            })
            .collect(),
    )
}

fn byte_size_from_text(value: &str) -> Option<ByteSize> { (!value.trim().is_empty()).then(|| ByteSize::new(value)) }

fn with_rule_mut(
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    mutate: impl FnOnce(&mut ClipDetectionRuleDto),
) -> Vec<ClipDetectionRuleDto> {
    let mut next = rules.to_vec();
    if let Some(rule) = next.get_mut(rule_idx) {
        mutate(rule);
    }
    next
}

fn with_condition_mut(
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    cond_idx: usize,
    mutate: impl FnOnce(&mut ClipConditionDto),
) -> Vec<ClipDetectionRuleDto> {
    with_rule_mut(rules, rule_idx, |rule| {
        if let Some(condition) = rule.conditions.get_mut(cond_idx) {
            mutate(condition);
        }
    })
}

fn switch_header_mode(hdr: &mut ClipHeaderConditionDto, mode: HeaderMatchMode) {
    match mode {
        HeaderMatchMode::Value => {
            hdr.value = Some(String::new());
            hdr.regex = None;
            hdr.present = None;
            hdr.t_regex = None;
        }
        HeaderMatchMode::Regex => {
            hdr.value = None;
            hdr.regex = Some(String::new());
            hdr.present = None;
            hdr.t_regex = None;
        }
        HeaderMatchMode::Present => {
            hdr.value = None;
            hdr.regex = None;
            hdr.present = Some(true);
            hdr.t_regex = None;
        }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub(super) struct ClipDetectionFormProps {
    pub rules: Vec<ClipDetectionRuleDto>,
    pub allow_write: bool,
    pub on_change: Callback<Vec<ClipDetectionRuleDto>>,
}

#[component]
pub(super) fn ClipDetectionForm(props: &ClipDetectionFormProps) -> Html {
    let translate = use_translation();
    let rules = &props.rules;
    let on_change = &props.on_change;

    let handle_add_rule = {
        let rules = rules.clone();
        let on_change = on_change.clone();
        Callback::from(move |_: String| {
            let mut next = rules.clone();
            next.push(default_rule());
            on_change.emit(next);
        })
    };

    if !props.allow_write {
        return render_readonly(&translate, rules);
    }

    html! {
        <Card class="tp__config-view__card">
            <div class="tp__clip-detection">
                if rules.is_empty() {
                    <span class="tp__clip-detection__empty">{translate.t(LABEL_NO_CLIP_RULES)}</span>
                } else {
                    { for rules.iter().enumerate().map(|(rule_idx, rule)| render_editable_rule(&translate, rules, rule_idx, rule, on_change)) }
                }
                <div class="tp__form-list__toolbar">
                    <TextButton
                        class="primary"
                        name="add_clip_rule"
                        icon="Add"
                        title={translate.t(LABEL_ADD_CLIP_RULE)}
                        onclick={handle_add_rule}
                    />
                </div>
            </div>
        </Card>
    }
}

fn render_readonly(translate: &YewI18n, rules: &[ClipDetectionRuleDto]) -> Html {
    html! {
        <Card class="tp__config-view__card">
            <div class="tp__clip-detection">
                if rules.is_empty() {
                    <span class="tp__clip-detection__empty">{translate.t(LABEL_NO_CLIP_RULES)}</span>
                } else {
                    { for rules.iter().enumerate().map(|(rule_idx, rule)| {
                        let title = format!("{} {}", translate.t(LABEL_CLIP_DETECTION_RULE), rule_idx + 1);
                        html! {
                            <TitledCard {title} key={format!("clip-rule-ro-{rule_idx}")}>
                                { config_field_child!(translate.t(LABEL_FILTER), "CLIP_DETECTION.FILTER", {
                                    html! { <span class="tp__form-field__value">{rule.filter.as_deref().unwrap_or("-")}</span> }
                                })}
                                { config_field_child!(translate.t(LABEL_CONDITIONS), "CLIP_DETECTION.CONDITIONS", {
                                    html! {
                                        <div class="tp__clip-detection__conditions">
                                            { for rule.conditions.iter().enumerate().map(|(cond_idx, cond)| {
                                                render_readonly_condition(translate, cond_idx, cond)
                                            })}
                                        </div>
                                    }
                                })}
                            </TitledCard>
                        }
                    })}
                }
            </div>
        </Card>
    }
}

fn render_readonly_condition(translate: &YewI18n, cond_idx: usize, cond: &ClipConditionDto) -> Html {
    let kind = ConditionKind::from_condition(cond);
    let summary = match cond {
        ClipConditionDto::ContentLength(cl) => {
            let min = cl.min.as_ref().map_or("-", ByteSize::as_str);
            let max = cl.max.as_ref().map_or("-", ByteSize::as_str);
            format!("{}: {min} / {}: {max}", translate.t(LABEL_MIN_SIZE), translate.t(LABEL_MAX_SIZE))
        }
        ClipConditionDto::Header(hdr) => {
            let detail = if let Some(value) = hdr.value.as_deref() {
                format!("{}: {value}", translate.t(LABEL_HEADER_MATCH_VALUE))
            } else if let Some(regex) = hdr.regex.as_deref() {
                format!("{}: {regex}", translate.t(LABEL_HEADER_MATCH_REGEX))
            } else {
                let state =
                    if hdr.present.unwrap_or(false) { translate.t(LABEL_PRESENT) } else { translate.t(LABEL_ABSENT) };
                state.clone()
            };
            format!("{} ({detail})", hdr.name)
        }
        ClipConditionDto::Payload(payload) => translate.t(payload_label_key(*payload)),
    };
    html! {
        <div class="tp__clip-detection__condition" key={format!("clip-cond-ro-{cond_idx}")}>
            <div class="tp__clip-detection__condition-row">
                <span class="tp__form-field__value">{format!("{}: {summary}", translate.t(kind.label_key()))}</span>
            </div>
        </div>
    }
}

fn render_editable_rule(
    translate: &YewI18n,
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    rule: &ClipDetectionRuleDto,
    on_change: &Callback<Vec<ClipDetectionRuleDto>>,
) -> Html {
    let title = format!("{} {}", translate.t(LABEL_CLIP_DETECTION_RULE), rule_idx + 1);
    let handle_remove_rule = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |(_, event): (String, MouseEvent)| {
            event.prevent_default();
            event.stop_propagation();
            let mut next = rules.clone();
            if rule_idx < next.len() {
                next.remove(rule_idx);
                on_change.emit(next);
            }
        })
    };
    let handle_filter_change = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |filter: Option<String>| {
            let normalized = filter.filter(|value| !value.trim().is_empty());
            on_change.emit(with_rule_mut(&rules, rule_idx, |target| {
                target.filter = normalized;
                target.t_filter = None;
            }));
        })
    };
    let handle_add_condition = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |_: String| {
            on_change.emit(with_rule_mut(&rules, rule_idx, |target| {
                target.conditions.push(ConditionKind::ContentLength.default_condition());
            }));
        })
    };

    html! {
        <TitledCard {title} key={format!("clip-rule-{rule_idx}")}>
            <div class="tp__clip-detection__rule-header">
                <span class="tp__clip-detection__empty"/>
                <IconButton
                    name={format!("remove_clip_rule_{rule_idx}")}
                    icon="Delete"
                    hint={translate.t(LABEL_REMOVE_CLIP_RULE)}
                    aria_label={Some(translate.t(LABEL_REMOVE_CLIP_RULE))}
                    onclick={handle_remove_rule}
                />
            </div>
            { config_field_child!(translate.t(LABEL_FILTER), "CLIP_DETECTION.FILTER", {
                html! { <FilterInput filter={rule.filter.clone().unwrap_or_default()} on_change={handle_filter_change} /> }
            })}
            { config_field_child!(translate.t(LABEL_CONDITIONS), "CLIP_DETECTION.CONDITIONS", {
                html! {
                    <div class="tp__clip-detection__conditions">
                        { for rule.conditions.iter().enumerate().map(|(cond_idx, condition)| {
                            render_editable_condition(translate, rules, rule_idx, cond_idx, condition, on_change)
                        })}
                        <TextButton
                            name={format!("add_clip_condition_{rule_idx}")}
                            icon="Add"
                            title={translate.t(LABEL_ADD_CONDITION)}
                            onclick={handle_add_condition}
                        />
                    </div>
                }
            })}
        </TitledCard>
    }
}

fn render_editable_condition(
    translate: &YewI18n,
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    cond_idx: usize,
    condition: &ClipConditionDto,
    on_change: &Callback<Vec<ClipDetectionRuleDto>>,
) -> Html {
    let kind = ConditionKind::from_condition(condition);
    let type_options = condition_kind_options(kind, translate);

    let handle_type_select = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let Some(next_kind) = selection_first(&selection).and_then(ConditionKind::from_id) {
                if next_kind != kind {
                    on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                        *cond = next_kind.default_condition();
                    }));
                }
            }
        })
    };

    let handle_remove_condition = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |(_, event): (String, MouseEvent)| {
            event.prevent_default();
            event.stop_propagation();
            on_change.emit(with_rule_mut(&rules, rule_idx, |target| {
                if cond_idx < target.conditions.len() {
                    target.conditions.remove(cond_idx);
                }
            }));
        })
    };

    let fields = match condition {
        ClipConditionDto::ContentLength(cl) => {
            render_content_length_fields(translate, rules, rule_idx, cond_idx, cl, on_change)
        }
        ClipConditionDto::Header(hdr) => render_header_fields(translate, rules, rule_idx, cond_idx, hdr, on_change),
        ClipConditionDto::Payload(payload) => {
            render_payload_fields(translate, rules, rule_idx, cond_idx, *payload, on_change)
        }
    };

    html! {
        <div class="tp__clip-detection__condition" key={format!("clip-cond-{rule_idx}-{cond_idx}")}>
            <div class="tp__clip-detection__condition-row">
                <div class="tp__clip-detection__condition-type">
                    { config_field_child!(translate.t(LABEL_CONDITION_TYPE), format!("CLIP_DETECTION.{}", kind.id().to_uppercase()), {
                        html! {
                            <Select
                                name={format!("clip_cond_type_{rule_idx}_{cond_idx}")}
                                aria_label={Some(translate.t(LABEL_CONDITION_TYPE))}
                                options={type_options}
                                on_select={handle_type_select}
                            />
                        }
                    })}
                </div>
                <div class="tp__clip-detection__condition-fields">
                    { fields }
                </div>
                <IconButton
                    name={format!("remove_clip_cond_{rule_idx}_{cond_idx}")}
                    icon="Delete"
                    hint={translate.t(LABEL_REMOVE_CONDITION)}
                    aria_label={Some(translate.t(LABEL_REMOVE_CONDITION))}
                    onclick={handle_remove_condition}
                />
            </div>
        </div>
    }
}

fn render_content_length_fields(
    translate: &YewI18n,
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    cond_idx: usize,
    cl: &ClipContentLengthDto,
    on_change: &Callback<Vec<ClipDetectionRuleDto>>,
) -> Html {
    let min_change = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |value: String| {
            on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                if let ClipConditionDto::ContentLength(cl) = cond {
                    cl.min = byte_size_from_text(&value);
                }
            }));
        })
    };
    let max_change = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |value: String| {
            on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                if let ClipConditionDto::ContentLength(cl) = cond {
                    cl.max = byte_size_from_text(&value);
                }
            }));
        })
    };

    html! {
        <>
            <Input
                name={format!("clip_min_{rule_idx}_{cond_idx}")}
                label={Some(translate.t(LABEL_MIN_SIZE))}
                placeholder={Some("1KB".to_string())}
                value={cl.min.as_ref().map_or_else(String::new, |v| v.as_str().to_string())}
                on_change={min_change}
            />
            <Input
                name={format!("clip_max_{rule_idx}_{cond_idx}")}
                label={Some(translate.t(LABEL_MAX_SIZE))}
                placeholder={Some("64MB".to_string())}
                value={cl.max.as_ref().map_or_else(String::new, |v| v.as_str().to_string())}
                on_change={max_change}
            />
        </>
    }
}

fn render_header_fields(
    translate: &YewI18n,
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    cond_idx: usize,
    hdr: &ClipHeaderConditionDto,
    on_change: &Callback<Vec<ClipDetectionRuleDto>>,
) -> Html {
    let mode = HeaderMatchMode::from_header(hdr);
    let mode_options = header_mode_options(mode, translate);

    let name_change = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |value: String| {
            on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                if let ClipConditionDto::Header(hdr) = cond {
                    hdr.name = value;
                }
            }));
        })
    };
    let mode_select = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let Some(next_mode) = selection_first(&selection).and_then(HeaderMatchMode::from_id) {
                if next_mode != mode {
                    on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                        if let ClipConditionDto::Header(hdr) = cond {
                            switch_header_mode(hdr, next_mode);
                        }
                    }));
                }
            }
        })
    };

    let matcher_field = match mode {
        HeaderMatchMode::Value => {
            let rules = rules.to_vec();
            let on_change = on_change.clone();
            html! {
                <Input
                    name={format!("clip_hdr_value_{rule_idx}_{cond_idx}")}
                    label={Some(translate.t(LABEL_HEADER_VALUE))}
                    placeholder={Some("video/mp2t".to_string())}
                    value={hdr.value.clone().unwrap_or_default()}
                    on_change={Callback::from(move |value: String| {
                        on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                            if let ClipConditionDto::Header(hdr) = cond {
                                hdr.value = Some(value);
                            }
                        }));
                    })}
                />
            }
        }
        HeaderMatchMode::Regex => {
            let rules = rules.to_vec();
            let on_change = on_change.clone();
            html! {
                <Input
                    name={format!("clip_hdr_regex_{rule_idx}_{cond_idx}")}
                    label={Some(translate.t(LABEL_REGEX))}
                    placeholder={Some("^nginx".to_string())}
                    value={hdr.regex.clone().unwrap_or_default()}
                    on_change={Callback::from(move |value: String| {
                        on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                            if let ClipConditionDto::Header(hdr) = cond {
                                hdr.regex = Some(value);
                                hdr.t_regex = None;
                            }
                        }));
                    })}
                />
            }
        }
        HeaderMatchMode::Present => {
            let present = hdr.present.unwrap_or(true);
            let options = present_options(present, translate);
            let rules = rules.to_vec();
            let on_change = on_change.clone();
            config_field_child!(translate.t(LABEL_HEADER_MATCH_PRESENT), {
                html! {
                    <Select
                        name={format!("clip_hdr_present_{rule_idx}_{cond_idx}")}
                        aria_label={Some(translate.t(LABEL_HEADER_MATCH_PRESENT))}
                        {options}
                        on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                            if let Some(flag) = selection_parse_first::<bool>(&selection) {
                                on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                                    if let ClipConditionDto::Header(hdr) = cond {
                                        hdr.present = Some(flag);
                                    }
                                }));
                            }
                        })}
                    />
                }
            })
        }
    };

    html! {
        <>
            <Input
                name={format!("clip_hdr_name_{rule_idx}_{cond_idx}")}
                label={Some(translate.t(LABEL_HEADER_NAME))}
                placeholder={Some("content-type".to_string())}
                value={hdr.name.clone()}
                on_change={name_change}
            />
            { config_field_child!(translate.t(LABEL_HEADER_MATCH_MODE), {
                html! {
                    <Select
                        name={format!("clip_hdr_mode_{rule_idx}_{cond_idx}")}
                        aria_label={Some(translate.t(LABEL_HEADER_MATCH_MODE))}
                        options={mode_options}
                        on_select={mode_select}
                    />
                }
            })}
            { matcher_field }
        </>
    }
}

fn render_payload_fields(
    translate: &YewI18n,
    rules: &[ClipDetectionRuleDto],
    rule_idx: usize,
    cond_idx: usize,
    payload: ClipPayload,
    on_change: &Callback<Vec<ClipDetectionRuleDto>>,
) -> Html {
    let options = payload_options(payload, translate);
    let on_select = {
        let rules = rules.to_vec();
        let on_change = on_change.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let Some(next_payload) = selection_parse_first::<ClipPayload>(&selection) {
                on_change.emit(with_condition_mut(&rules, rule_idx, cond_idx, |cond| {
                    *cond = ClipConditionDto::Payload(next_payload);
                }));
            }
        })
    };

    config_field_child!(translate.t(LABEL_CLIP_PAYLOAD), {
        html! {
            <Select
                name={format!("clip_payload_{rule_idx}_{cond_idx}")}
                aria_label={Some(translate.t(LABEL_CLIP_PAYLOAD))}
                {options}
                {on_select}
            />
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_detection_translations_exist_in_all_seven_locales() -> Result<(), serde_json::Error> {
        let locales = [
            ("ar", include_str!("../../../../../public/assets/i18n/ar.json")),
            ("de", include_str!("../../../../../public/assets/i18n/de.json")),
            ("en", include_str!("../../../../../public/assets/i18n/en.json")),
            ("es", include_str!("../../../../../public/assets/i18n/es.json")),
            ("fr", include_str!("../../../../../public/assets/i18n/fr.json")),
            ("ru", include_str!("../../../../../public/assets/i18n/ru.json")),
            ("tr", include_str!("../../../../../public/assets/i18n/tr.json")),
        ];
        let pointers = [
            "/LABEL/CLIP_DETECTION",
            "/LABEL/CLIP_DETECTION_RULE",
            "/LABEL/ADD_CLIP_RULE",
            "/LABEL/REMOVE_CLIP_RULE",
            "/LABEL/NO_CLIP_RULES",
            "/LABEL/CONDITIONS",
            "/LABEL/ADD_CONDITION",
            "/LABEL/REMOVE_CONDITION",
            "/LABEL/CONDITION_TYPE",
            "/LABEL/CLIP_CONTENT_LENGTH",
            "/LABEL/CLIP_HEADER",
            "/LABEL/CLIP_PAYLOAD",
            "/LABEL/MIN_SIZE",
            "/LABEL/MAX_SIZE",
            "/LABEL/HEADER_MATCH_MODE",
            "/LABEL/HEADER_MATCH_VALUE",
            "/LABEL/HEADER_MATCH_REGEX",
            "/LABEL/HEADER_MATCH_PRESENT",
            "/LABEL/REGEX",
            "/LABEL/PRESENT",
            "/LABEL/ABSENT",
            "/LABEL/CLIP_PAYLOAD_TS",
            "/LABEL/CLIP_PAYLOAD_HLS",
            "/LABEL/CLIP_PAYLOAD_OTHER",
            "/EXPLANATION/CLIP_DETECTION/FILTER",
            "/EXPLANATION/CLIP_DETECTION/CONDITIONS",
            "/EXPLANATION/CLIP_DETECTION/CONTENT_LENGTH",
            "/EXPLANATION/CLIP_DETECTION/HEADER",
            "/EXPLANATION/CLIP_DETECTION/PAYLOAD",
        ];

        for (locale, source) in locales {
            let json: serde_json::Value = serde_json::from_str(source)?;
            for pointer in pointers {
                assert!(
                    json.pointer(pointer).and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty()),
                    "missing {pointer} in {locale}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn condition_kind_and_header_mode_helpers_round_trip() {
        let mut rules = vec![default_rule()];
        assert_eq!(ConditionKind::from_condition(&rules[0].conditions[0]), ConditionKind::ContentLength);

        rules = with_condition_mut(&rules, 0, 0, |c| *c = ConditionKind::Header.default_condition());
        let ClipConditionDto::Header(hdr) = &rules[0].conditions[0] else {
            panic!("expected header condition");
        };
        assert_eq!(HeaderMatchMode::from_header(hdr), HeaderMatchMode::Value);

        rules = with_condition_mut(&rules, 0, 0, |c| {
            if let ClipConditionDto::Header(h) = c {
                switch_header_mode(h, HeaderMatchMode::Regex);
            }
        });
        let ClipConditionDto::Header(hdr) = &rules[0].conditions[0] else {
            panic!("expected header condition");
        };
        assert_eq!(HeaderMatchMode::from_header(hdr), HeaderMatchMode::Regex);
        assert!(hdr.value.is_none() && hdr.regex.is_some() && hdr.present.is_none());

        rules = with_condition_mut(&rules, 0, 0, |c| {
            if let ClipConditionDto::Header(h) = c {
                switch_header_mode(h, HeaderMatchMode::Present);
            }
        });
        let ClipConditionDto::Header(hdr) = &rules[0].conditions[0] else {
            panic!("expected header condition");
        };
        assert_eq!(HeaderMatchMode::from_header(hdr), HeaderMatchMode::Present);
        assert_eq!(hdr.present, Some(true));
        assert!(hdr.value.is_none() && hdr.regex.is_none());

        assert_eq!(byte_size_from_text("  "), None);
        assert_eq!(byte_size_from_text("64MB"), Some(ByteSize::new("64MB")));
    }
}
