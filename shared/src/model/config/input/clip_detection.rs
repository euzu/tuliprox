use crate::{
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::{ByteSize, Bytes, PatternTemplate, REGEX_CACHE},
    utils::is_blank_optional_string,
};
use regex::Regex;
use std::sync::Arc;

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ClipPayload {
    #[default]
    Ts,
    Hls,
    Other,
}

#[derive(Debug, Clone, Default, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipContentLengthDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<ByteSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<ByteSize>,
    #[serde(skip)]
    pub t_min: Option<Bytes>,
    #[serde(skip)]
    pub t_max: Option<Bytes>,
}

impl PartialEq for ClipContentLengthDto {
    fn eq(&self, other: &Self) -> bool { self.min == other.min && self.max == other.max }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipHeaderConditionDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub present: Option<bool>,
    #[serde(skip)]
    pub t_regex: Option<Arc<Regex>>,
}

impl PartialEq for ClipHeaderConditionDto {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.value == other.value
            && self.regex == other.regex
            && self.present == other.present
    }
}

impl Eq for ClipHeaderConditionDto {}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipConditionDto {
    ContentLength(ClipContentLengthDto),
    Header(ClipHeaderConditionDto),
    Payload(ClipPayload),
}

#[derive(Debug, Clone, Default, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipDetectionRuleDto {
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<ClipConditionDto>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl PartialEq for ClipDetectionRuleDto {
    fn eq(&self, other: &Self) -> bool { self.filter == other.filter && self.conditions == other.conditions }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipDetectionDto {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ClipDetectionRuleDto>,
}

impl ClipDetectionDto {
    #[must_use]
    pub fn is_empty(&self) -> bool { self.rules.is_empty() }

    #[must_use]
    pub fn is_none_or_empty(cfg: &Option<Self>) -> bool { cfg.as_ref().is_none_or(Self::is_empty) }

    pub fn prepare(&mut self, input_name: &str, templates: Option<&[PatternTemplate]>) -> Result<(), TuliproxError> {
        for (rule_idx, rule) in self.rules.iter_mut().enumerate() {
            if let Some(raw_filter) = rule.filter.as_deref() {
                if raw_filter.trim().is_empty() {
                    rule.filter = None;
                    rule.t_filter = None;
                } else {
                    rule.t_filter = Some(get_filter(raw_filter, templates).map_err(|err| {
                        TuliproxError::ConfigInput(format!(
                            "clip_detection rule {rule_idx} of input '{input_name}': invalid filter: {err}"
                        ))
                    })?);
                }
            } else {
                rule.t_filter = None;
            }

            if rule.conditions.is_empty() {
                return Err(TuliproxError::ConfigInput(format!(
                    "clip_detection rule {rule_idx} of input '{input_name}' requires at least one condition"
                )));
            }

            for condition in &mut rule.conditions {
                match condition {
                    ClipConditionDto::ContentLength(cl) => {
                        prepare_content_length(input_name, rule_idx, cl)?;
                    }
                    ClipConditionDto::Header(hdr) => {
                        prepare_header_condition(input_name, rule_idx, hdr)?;
                    }
                    ClipConditionDto::Payload(_) => {}
                }
            }
        }
        Ok(())
    }
}

fn prepare_content_length(
    input_name: &str,
    rule_idx: usize,
    cl: &mut ClipContentLengthDto,
) -> Result<(), TuliproxError> {
    if cl.min.is_none() && cl.max.is_none() {
        return Err(TuliproxError::ConfigInput(format!(
            "clip_detection rule {rule_idx} of input '{input_name}': content_length requires at least one of min or max"
        )));
    }
    let min_bytes = cl
        .min
        .as_ref()
        .map(|size| {
            size.parse_bytes().map_err(|err| {
                TuliproxError::ConfigInput(format!(
                    "clip_detection rule {rule_idx} of input '{input_name}': invalid content_length.min '{}': {err}",
                    size.as_str()
                ))
            })
        })
        .transpose()?;
    let max_bytes = cl
        .max
        .as_ref()
        .map(|size| {
            size.parse_bytes().map_err(|err| {
                TuliproxError::ConfigInput(format!(
                    "clip_detection rule {rule_idx} of input '{input_name}': invalid content_length.max '{}': {err}",
                    size.as_str()
                ))
            })
        })
        .transpose()?;
    if let (Some(min_b), Some(max_b)) = (min_bytes, max_bytes) {
        if min_b > max_b {
            return Err(TuliproxError::ConfigInput(format!(
                "clip_detection rule {rule_idx} of input '{input_name}': content_length.min ({}) must not exceed content_length.max ({})",
                min_b.get(),
                max_b.get()
            )));
        }
    }
    cl.t_min = min_bytes;
    cl.t_max = max_bytes;
    Ok(())
}

fn prepare_header_condition(
    input_name: &str,
    rule_idx: usize,
    hdr: &mut ClipHeaderConditionDto,
) -> Result<(), TuliproxError> {
    hdr.name = hdr.name.trim().to_string();
    if hdr.name.is_empty() {
        return Err(TuliproxError::ConfigInput(format!(
            "clip_detection rule {rule_idx} of input '{input_name}': header condition requires a non-empty name"
        )));
    }
    let matcher_count = u8::from(hdr.value.is_some()) + u8::from(hdr.regex.is_some()) + u8::from(hdr.present.is_some());
    if matcher_count != 1 {
        return Err(TuliproxError::ConfigInput(format!(
            "clip_detection rule {rule_idx} of input '{input_name}': header '{}' must specify exactly one of value, regex, or present",
            hdr.name
        )));
    }
    hdr.t_regex = if let Some(pattern) = hdr.regex.as_deref() {
        // An empty pattern matches every value, so the rule would fire on any answer with this header.
        if pattern.trim().is_empty() {
            return Err(TuliproxError::ConfigInput(format!(
                "clip_detection rule {rule_idx} of input '{input_name}': header '{}' has an empty regex",
                hdr.name
            )));
        }
        Some(REGEX_CACHE.get_or_compile(pattern).map_err(|err| {
            TuliproxError::ConfigInput(format!(
                "clip_detection rule {rule_idx} of input '{input_name}': invalid regex for header '{}': {err}",
                hdr.name
            ))
        })?)
    } else {
        None
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        foundation::prepare_templates,
        model::{ConfigInputDto, InputType},
        utils::Internable,
    };
    use std::collections::HashSet;

    fn prepare_input(dto: &mut ConfigInputDto, templates: Option<&[PatternTemplate]>) -> Result<u16, TuliproxError> {
        dto.prepare(0, false, &HashSet::new(), templates)
    }

    #[test]
    fn yaml_round_trip_without_clip_detection_stays_unchanged() {
        let yaml = "name: provider_a\ntype: xtream\nurl: http://example.com\nusername: u\npassword: p\n";
        let dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("deserializes");
        assert!(dto.clip_detection.is_none());
        let encoded = serde_saphyr::to_string(&dto).expect("serializes");
        assert!(!encoded.contains("clip_detection"), "{encoded}");
        let restored: ConfigInputDto = serde_saphyr::from_str(&encoded).expect("round trips");
        assert_eq!(restored, dto);
    }

    #[test]
    fn yaml_shape_parses_and_prepares_all_condition_types() {
        let yaml = r#"
name: provider_a
type: m3u
url: http://example.com/list.m3u
clip_detection:
  rules:
    - filter: 'Group ~ "Sports"'
      conditions:
        - content_length: { max: 64MB }
        - header: { name: content-type, value: 'video/mp2t' }
        - header: { name: server, regex: '^nginx' }
        - header: { name: accept-ranges, present: true }
        - payload: ts
"#;
        let mut dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("deserializes");
        prepare_input(&mut dto, None).expect("prepares");
        let clip = dto.clip_detection.as_ref().expect("clip_detection present");
        assert_eq!(clip.rules.len(), 1);
        let rule = &clip.rules[0];
        assert!(rule.t_filter.is_some());
        assert_eq!(rule.conditions.len(), 5);
        match &rule.conditions[0] {
            ClipConditionDto::ContentLength(cl) => {
                assert_eq!(cl.t_min, None);
                assert_eq!(cl.t_max, Some(Bytes::new(64 * 1024 * 1024)));
            }
            other => panic!("unexpected condition: {other:?}"),
        }
        match &rule.conditions[2] {
            ClipConditionDto::Header(hdr) => assert!(hdr.t_regex.is_some()),
            other => panic!("unexpected condition: {other:?}"),
        }

        let json = serde_json::to_string(&dto).expect("serializes json");
        let from_json: ConfigInputDto = serde_json::from_str(&json).expect("deserializes json");
        assert_eq!(from_json, dto);
    }

    #[test]
    fn validation_rejects_invalid_rules_with_input_and_rule_index() {
        let make_input = |rules| ConfigInputDto {
            name: "provider_x".intern(),
            input_type: InputType::M3u,
            url: "http://example.com/list.m3u".to_string(),
            clip_detection: Some(ClipDetectionDto { rules }),
            ..ConfigInputDto::default()
        };

        // Empty conditions
        let mut dto = make_input(vec![ClipDetectionRuleDto { filter: None, conditions: vec![], t_filter: None }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");

        // Invalid regex
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::Header(ClipHeaderConditionDto {
                name: "server".to_string(),
                regex: Some("[".to_string()),
                ..Default::default()
            })],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");

        // Empty regex would match every value of the header
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::Header(ClipHeaderConditionDto {
                name: "server".to_string(),
                regex: Some("  ".to_string()),
                ..Default::default()
            })],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("empty regex"), "{err}");

        // Content length min > max
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::ContentLength(ClipContentLengthDto {
                min: Some(ByteSize::new("65MB")),
                max: Some(ByteSize::new("64MB")),
                t_min: None,
                t_max: None,
            })],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");

        // Content length neither min nor max
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::ContentLength(ClipContentLengthDto::default())],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");

        // Header with two matchers
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::Header(ClipHeaderConditionDto {
                name: "server".to_string(),
                value: Some("nginx".to_string()),
                regex: Some("^nginx".to_string()),
                present: None,
                t_regex: None,
            })],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");

        // Header with zero matchers
        let mut dto = make_input(vec![ClipDetectionRuleDto {
            filter: None,
            conditions: vec![ClipConditionDto::Header(ClipHeaderConditionDto {
                name: "server".to_string(),
                ..Default::default()
            })],
            t_filter: None,
        }]);
        let err = prepare_input(&mut dto, None).unwrap_err().to_string();
        assert!(err.contains("provider_x") && err.contains("rule 0"), "{err}");
    }

    #[test]
    fn filter_supports_templates() {
        let mut templates = vec![PatternTemplate {
            name: "SPORTS".to_string(),
            value: crate::model::TemplateValue::Single("Group ~ \"Sports\"".to_string()),
            placeholder: String::new(),
        }];
        let prepared = prepare_templates(&mut templates).expect("templates prepare");
        let mut dto = ConfigInputDto {
            name: "provider_t".intern(),
            input_type: InputType::M3u,
            url: "http://example.com/list.m3u".to_string(),
            clip_detection: Some(ClipDetectionDto {
                rules: vec![ClipDetectionRuleDto {
                    filter: Some("!SPORTS!".to_string()),
                    conditions: vec![ClipConditionDto::Payload(ClipPayload::Ts)],
                    t_filter: None,
                }],
            }),
            ..ConfigInputDto::default()
        };
        prepare_input(&mut dto, Some(&prepared)).expect("templated clip filter prepares");
        assert!(dto.clip_detection.as_ref().unwrap().rules[0].t_filter.is_some());
    }
}
