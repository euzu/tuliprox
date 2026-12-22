use crate::{
    error::TuliproxError,
    foundation::apply_templates_to_pattern_single,
    model::{ItemField, PatternTemplate, Prepare},
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRenameDto {
    pub field: ItemField,
    pub pattern: String,
    pub new_name: String,
    #[serde(skip)]
    pub t_pattern: Option<String>,
}

impl PartialEq for ConfigRenameDto {
    fn eq(&self, other: &Self) -> bool {
        self.field == other.field && self.pattern == other.pattern && self.new_name == other.new_name
    }
}

impl Prepare for ConfigRenameDto {
    type Ctx<'a> = Option<&'a [PatternTemplate]>;

    fn prepare(&mut self, templates: Self::Ctx<'_>) -> Result<(), TuliproxError> {
        if templates.is_none()
            && self.pattern.len() >= 2
            && self.pattern.starts_with('!')
            && self.pattern.ends_with('!')
        {
            log::warn!(
                "Rename pattern '{}' for field {:?} looks like a template placeholder, but no templates were provided. Treating it as literal regex.",
                self.pattern,
                self.field
            );
        }
        let resolved_pattern = apply_templates_to_pattern_single(&self.pattern, templates)?;
        if let Err(err) = crate::model::REGEX_CACHE.get_or_compile(&resolved_pattern) {
            return Err(TuliproxError::RegexCompile(format!("{resolved_pattern} {err}")));
        }
        self.t_pattern = Some(resolved_pattern);
        Ok(())
    }
}

/// Fields whose setter accepts a renamed value.
///
/// Mirrors `set_field_value`: `Type`, `Quality`, `Rating`, `Votes` and
/// `Year` are derived or read only, so a rename rule for them compiles
/// but never changes an item. The editor offers only these fields for
/// new rules and keeps existing rules for other fields untouched.
pub const RENAME_WRITABLE_FIELDS: [ItemField; 9] = [
    ItemField::Group,
    ItemField::Name,
    ItemField::Title,
    ItemField::Genre,
    ItemField::Url,
    ItemField::Input,
    ItemField::Caption,
    ItemField::EpgId,
    ItemField::Chno,
];

pub fn rename_field_writable(field: ItemField) -> bool { RENAME_WRITABLE_FIELDS.contains(&field) }

/// Resolve templates in a rename pattern and check that it compiles.
///
/// An unknown `!NAME!` placeholder stays literal, as in `prepare`, so
/// it is not an error. An empty pattern is rejected here even though
/// the backend prepare accepts it: the editor must not save a rule
/// that matches every value.
pub fn validate_rename_pattern(pattern: &str, templates: Option<&[PatternTemplate]>) -> Result<String, TuliproxError> {
    let resolved = apply_templates_to_pattern_single(pattern, templates)?;
    if resolved.is_empty() {
        return Err(TuliproxError::RegexCompile("empty rename pattern".to_string()));
    }
    // Not cached: the editor checks every keystroke.
    regex::Regex::new(&resolved).map_err(|err| TuliproxError::RegexCompile(format!("{resolved}: {err}")))?;
    Ok(resolved)
}

/// One rename replacement step. The backend calls this per rule; the
/// replacement syntax is the regex crate syntax (`$1`, `$name`, `$$`).
pub fn apply_rename_replacement<'a>(
    pattern: &regex::Regex,
    new_name: &str,
    value: &'a str,
) -> std::borrow::Cow<'a, str> {
    pattern.replace_all(value, new_name)
}

fn resolved_rule_pattern(
    rule: &ConfigRenameDto,
    templates: Option<&[PatternTemplate]>,
) -> Result<String, TuliproxError> {
    match &rule.t_pattern {
        Some(resolved) => Ok(resolved.clone()),
        None => apply_templates_to_pattern_single(&rule.pattern, templates),
    }
}

/// Apply every rule for `field` to `value`, in list order.
///
/// This is the pure text part of the backend rename stage: the backend
/// reads the field, applies the rules one after the other, and writes
/// back through its setter. A channel number the setter refuses keeps
/// its old value.
pub fn apply_rename_rules(
    rules: &[ConfigRenameDto],
    templates: Option<&[PatternTemplate]>,
    field: ItemField,
    value: &str,
) -> Result<String, TuliproxError> {
    let mut current = value.to_string();
    for rule in rules.iter().filter(|rule| rule.field == field) {
        let resolved = resolved_rule_pattern(rule, templates)?;
        let pattern = crate::model::REGEX_CACHE.get_or_compile(&resolved)?;
        let renamed = apply_rename_replacement(&pattern, &rule.new_name, &current).into_owned();
        if field != ItemField::Chno {
            current = renamed;
        } else if let Ok(chno) = renamed.parse::<u32>() {
            current = chno.to_string();
        }
    }
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        foundation::set_field_value,
        model::{PlaylistItem, PlaylistItemHeader, PlaylistItemType, TemplateValue},
    };
    use strum::IntoEnumIterator;

    #[test]
    fn prepare_does_not_resolve_pattern_in_place() {
        let templates = vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single("US.*".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }];

        let mut rename = ConfigRenameDto {
            field: crate::model::ItemField::Group,
            pattern: "!GROUP_PATTERN!".to_string(),
            new_name: "US".to_string(),
            t_pattern: None,
        };

        assert!(rename.prepare(Some(&templates)).is_ok());

        assert_eq!(rename.pattern, "!GROUP_PATTERN!");
        assert_eq!(rename.t_pattern.as_deref(), Some("US.*"));
    }

    #[test]
    fn prepare_without_templates_keeps_pattern_value() {
        let original_pattern = "!GROUP_PATTERN!".to_string();
        let mut rename = ConfigRenameDto {
            field: crate::model::ItemField::Group,
            pattern: original_pattern.clone(),
            new_name: "US".to_string(),
            t_pattern: None,
        };

        assert!(rename.prepare(None).is_ok());

        assert_eq!(rename.pattern, original_pattern);
        assert_eq!(rename.t_pattern.as_deref(), Some("!GROUP_PATTERN!"));
    }

    fn rule(field: ItemField, pattern: &str, new_name: &str) -> ConfigRenameDto {
        ConfigRenameDto { field, pattern: pattern.to_string(), new_name: new_name.to_string(), t_pattern: None }
    }

    fn group_templates() -> Vec<PatternTemplate> {
        vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single("^US".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }]
    }

    #[test]
    fn writable_fields_match_set_field_value() {
        for field in ItemField::iter() {
            let mut item = PlaylistItem { header: PlaylistItemHeader::default() };
            item.header.item_type = PlaylistItemType::Video;
            assert_eq!(rename_field_writable(field), set_field_value(&mut item, field, "7"), "{field}");
        }
    }

    #[test]
    fn rules_follow_the_setter_for_channel_numbers_and_empty_patterns() {
        let apply = |rule: ConfigRenameDto, value: &str| {
            apply_rename_rules(std::slice::from_ref(&rule), None, rule.field, value).expect("rule applies")
        };
        assert_eq!(apply(rule(ItemField::Chno, "^1$", "CH1"), "1"), "1");
        assert_eq!(apply(rule(ItemField::Chno, "^1$", "007"), "1"), "7");
        assert_eq!(apply(rule(ItemField::Name, "", "-"), "ab"), "-a-b-");
    }

    #[test]
    fn validate_rejects_empty_and_invalid_patterns() {
        assert!(validate_rename_pattern("", None).is_err());
        assert!(validate_rename_pattern("^(", None).is_err());
        assert_eq!(validate_rename_pattern("^US", None).expect("valid pattern"), "^US");
    }

    #[test]
    fn validate_resolves_templates_like_prepare() {
        let templates = group_templates();
        assert_eq!(
            validate_rename_pattern("!GROUP_PATTERN! (.*)", Some(&templates)).expect("template pattern"),
            "^US (.*)"
        );
    }

    #[test]
    fn validate_keeps_unknown_template_literal_like_prepare() {
        assert_eq!(validate_rename_pattern("!NOPE!", None).expect("unknown template stays literal"), "!NOPE!");
    }

    #[test]
    fn apply_rules_runs_in_order_for_the_chosen_field_only() {
        let rules = vec![
            rule(ItemField::Group, "^DE", "1. DE"),
            rule(ItemField::Name, "Sports", "News"),
            rule(ItemField::Group, "DE", "XX"),
        ];
        assert_eq!(
            apply_rename_rules(&rules, None, ItemField::Group, "DE Sports").expect("rules apply"),
            "1. XX Sports"
        );
        assert_eq!(apply_rename_rules(&rules, None, ItemField::Name, "DE Sports").expect("rules apply"), "DE News");
        assert_eq!(apply_rename_rules(&rules, None, ItemField::Url, "DE Sports").expect("no rule"), "DE Sports");
    }

    #[test]
    fn apply_rules_supports_capture_groups_and_templates() {
        let templates = group_templates();
        let rules = vec![rule(ItemField::Group, "!GROUP_PATTERN! (.*)", "US: $1")];
        assert_eq!(
            apply_rename_rules(&rules, Some(&templates), ItemField::Group, "US Sports").expect("template rule"),
            "US: Sports"
        );
        let rules = vec![rule(ItemField::Group, "^DE(.*)", "1. DE$1")];
        assert_eq!(
            apply_rename_rules(&rules, None, ItemField::Group, "DE Sports").expect("capture rule"),
            "1. DE Sports"
        );
    }

    #[test]
    fn apply_rules_rejects_invalid_pattern() {
        let rules = vec![rule(ItemField::Group, "^(", "x")];
        assert!(apply_rename_rules(&rules, None, ItemField::Group, "DE").is_err());
    }
}
