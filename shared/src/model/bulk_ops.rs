use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Largest channel number the override validation accepts for `chno`.
pub const MAX_CHNO: u32 = 999_999;

/// A bulk operation failure with the i18n message key the UI shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkOpError {
    pub message_key: &'static str,
}

impl BulkOpError {
    #[must_use]
    pub const fn new(message_key: &'static str) -> Self { Self { message_key } }
}

impl std::fmt::Display for BulkOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.message_key) }
}

impl std::error::Error for BulkOpError {}

/// Plans sequential channel numbers for `count` items in selection order.
///
/// `used` holds the channel numbers of items outside the selection. With
/// `skip_used` the plan steps over every used number; without it only the
/// start and step are validated. Every planned number must fit `MAX_CHNO`.
pub fn plan_channel_numbers(
    start: u32,
    step: u32,
    count: usize,
    used: &BTreeSet<u32>,
    skip_used: bool,
) -> Result<Vec<u32>, BulkOpError> {
    if start < 1 {
        return Err(BulkOpError::new("error.bulk_start_invalid"));
    }
    if step < 1 {
        return Err(BulkOpError::new("error.bulk_step_invalid"));
    }
    if start > MAX_CHNO {
        return Err(BulkOpError::new("error.bulk_chno_overflow"));
    }
    let mut numbers = Vec::with_capacity(count);
    let mut current = u64::from(start);
    for _ in 0..count {
        if skip_used {
            while current <= u64::from(MAX_CHNO) && used.contains(&(current as u32)) {
                current += u64::from(step);
            }
        }
        if current > u64::from(MAX_CHNO) {
            return Err(BulkOpError::new("error.bulk_chno_overflow"));
        }
        numbers.push(current as u32);
        current += u64::from(step);
    }
    Ok(numbers)
}

/// How a name or title rewrite transforms one value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NameRewriteSpecDto {
    Regex { pattern: String, replacement: String },
    Prefix { prefix: String },
    Suffix { suffix: String },
}

impl NameRewriteSpecDto {
    /// Compiles a regex spec once so a preview over many items compiles it one time.
    pub fn compile_regex(&self) -> Result<Option<regex::Regex>, BulkOpError> {
        match self {
            Self::Regex { pattern, .. } => {
                regex::Regex::new(pattern).map(Some).map_err(|_| BulkOpError::new("error.bulk_invalid_regex"))
            }
            Self::Prefix { .. } | Self::Suffix { .. } => Ok(None),
        }
    }
}

/// Rewrites one value with `spec`, compiled by the caller through [`NameRewriteSpecDto::compile_regex`].
///
/// An empty result is an error so the caller can skip and list that item.
pub fn rewrite_value(
    current: &str,
    spec: &NameRewriteSpecDto,
    compiled: Option<&regex::Regex>,
) -> Result<String, BulkOpError> {
    let result = match spec {
        NameRewriteSpecDto::Regex { pattern, replacement } => {
            let owned;
            let re = if let Some(re) = compiled {
                re
            } else {
                owned = regex::Regex::new(pattern).map_err(|_| BulkOpError::new("error.bulk_invalid_regex"))?;
                &owned
            };
            re.replace_all(current, replacement.as_str()).into_owned()
        }
        NameRewriteSpecDto::Prefix { prefix } => format!("{prefix}{current}"),
        NameRewriteSpecDto::Suffix { suffix } => format!("{current}{suffix}"),
    };
    let result = result.trim().to_string();
    if result.is_empty() {
        return Err(BulkOpError::new("error.bulk_empty_result"));
    }
    Ok(result)
}

/// Rewrites one value, compiling a regex spec on the spot.
pub fn rewrite_value_auto(current: &str, spec: &NameRewriteSpecDto) -> Result<String, BulkOpError> {
    let compiled = spec.compile_regex()?;
    rewrite_value(current, spec, compiled.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(values: &[u32]) -> BTreeSet<u32> { values.iter().copied().collect() }

    #[test]
    fn numbering_follows_step_skips_used_and_reports_exact_errors() {
        assert_eq!(plan_channel_numbers(10, 2, 3, &used(&[]), false), Ok(vec![10, 12, 14]));
        assert_eq!(plan_channel_numbers(1, 1, 4, &used(&[2, 4]), true), Ok(vec![1, 3, 5, 6]));
        assert_eq!(plan_channel_numbers(1, 1, 3, &used(&[2, 4]), false), Ok(vec![1, 2, 3]));
        assert_eq!(
            plan_channel_numbers(0, 1, 1, &used(&[]), false).map_err(|e| e.message_key),
            Err("error.bulk_start_invalid")
        );
        assert_eq!(
            plan_channel_numbers(1, 0, 1, &used(&[]), false).map_err(|e| e.message_key),
            Err("error.bulk_step_invalid")
        );
        assert_eq!(
            plan_channel_numbers(999_999, 1, 2, &used(&[]), false).map_err(|e| e.message_key),
            Err("error.bulk_chno_overflow")
        );
        assert_eq!(
            plan_channel_numbers(999_999, 1, 1, &used(&[999_999]), true).map_err(|e| e.message_key),
            Err("error.bulk_chno_overflow")
        );
        assert_eq!(plan_channel_numbers(5, 1, 0, &used(&[]), true), Ok(vec![]));
    }

    #[test]
    fn rewrite_supports_capture_groups_prefix_and_suffix() {
        let regex_spec =
            NameRewriteSpecDto::Regex { pattern: r"^(.*) \[HD\]$".to_string(), replacement: "$1".to_string() };
        assert_eq!(rewrite_value_auto("News [HD]", &regex_spec), Ok("News".to_string()));
        let swap =
            NameRewriteSpecDto::Regex { pattern: r"^(\w+) (\w+)$".to_string(), replacement: "$2 $1".to_string() };
        assert_eq!(rewrite_value_auto("Alpha Beta", &swap), Ok("Beta Alpha".to_string()));
        assert_eq!(
            rewrite_value_auto("Alpha", &NameRewriteSpecDto::Prefix { prefix: "DE: ".to_string() }),
            Ok("DE: Alpha".to_string())
        );
        assert_eq!(
            rewrite_value_auto("Alpha", &NameRewriteSpecDto::Suffix { suffix: " HD".to_string() }),
            Ok("Alpha HD".to_string())
        );
        assert_eq!(
            rewrite_value_auto("Alpha", &NameRewriteSpecDto::Prefix { prefix: String::new() }),
            Ok("Alpha".to_string())
        );
    }

    #[test]
    fn rewrite_reports_invalid_regex_and_empty_results() {
        let bad = NameRewriteSpecDto::Regex { pattern: "(".to_string(), replacement: "x".to_string() };
        assert_eq!(rewrite_value_auto("Alpha", &bad).map_err(|e| e.message_key), Err("error.bulk_invalid_regex"));
        let wipe = NameRewriteSpecDto::Regex { pattern: r"^.*$".to_string(), replacement: String::new() };
        assert_eq!(rewrite_value_auto("Alpha", &wipe).map_err(|e| e.message_key), Err("error.bulk_empty_result"));
        let blank = NameRewriteSpecDto::Regex { pattern: "Alpha".to_string(), replacement: "  ".to_string() };
        assert_eq!(rewrite_value_auto("Alpha", &blank).map_err(|e| e.message_key), Err("error.bulk_empty_result"));
    }

    #[test]
    fn rewrite_trims_surrounding_whitespace_so_the_result_passes_name_validation() {
        let strip = NameRewriteSpecDto::Regex { pattern: r"^\[UK\]".to_string(), replacement: String::new() };
        assert_eq!(rewrite_value_auto("[UK] News", &strip), Ok("News".to_string()));
        let suffix_space = NameRewriteSpecDto::Regex { pattern: r"(\S+)$".to_string(), replacement: "$1 ".to_string() };
        assert_eq!(rewrite_value_auto("News", &suffix_space), Ok("News".to_string()));
    }
}
