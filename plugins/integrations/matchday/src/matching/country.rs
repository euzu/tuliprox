//! Country-name resolution for national-team matching.
//!
//! Streams write country names in the broadcaster's language ("Brasil",
//! "Marruecos", "Écosse"), while the provider's team names use one English
//! canonical form ("Brazil", "Morocco", "Scotland"). The table maps every
//! variant to that canonical form; it is a compact static list rather than a
//! locale database, covering the FIFA members and broadcaster languages that
//! actually appear in football, rugby and Olympic stream names.
//!
//! Club names are not covered here: they are stable across locales and handled
//! by the city and team-alias tables instead.

use deunicode::deunicode;
use std::{collections::HashMap, sync::OnceLock};

const COUNTRIES_JSON: &str = include_str!("../../data/matching/countries.json");

/// The same normalization the matching tables use: transliterate, lowercase,
/// fold punctuation to spaces, collapse whitespace.
#[must_use]
pub fn normalize(name: &str) -> String {
    let folded = deunicode(name.trim()).to_lowercase();
    let cleaned: String =
        folded.chars().map(|character| if character.is_alphanumeric() { character } else { ' ' }).collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn table() -> &'static HashMap<String, String> {
    static TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let pairs: Vec<(String, String)> = serde_json::from_str::<Vec<(String, String)>>(COUNTRIES_JSON)
            .map(|pairs| {
                pairs.into_iter().map(|(variant, canonical)| (normalize(&variant), normalize(&canonical))).collect()
            })
            .unwrap_or_default();
        pairs.into_iter().collect()
    })
}

/// Every normalized variant that stands for `canonical`.
pub(crate) fn variants_for(canonical: &str) -> &'static [String] {
    static REVERSE: OnceLock<std::collections::HashMap<String, Vec<String>>> = OnceLock::new();
    static EMPTY: &[String] = &[];
    let map = REVERSE.get_or_init(|| {
        let pairs: Vec<(String, String)> =
            serde_json::from_str::<Vec<(String, String)>>(COUNTRIES_JSON).unwrap_or_default();
        let mut reverse: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        for (variant, canonical_name) in pairs {
            let variant = normalize(&variant);
            let canonical_name = normalize(&canonical_name);
            if variant.is_empty() || canonical_name.is_empty() {
                continue;
            }
            let list = reverse.entry(canonical_name).or_default();
            if !list.contains(&variant) {
                list.push(variant);
            }
        }
        reverse
    });
    map.get(&normalize(canonical)).map_or(EMPTY, Vec::as_slice)
}

/// The normalized canonical country name `name` stands for, if any.
///
/// The answer is in the same shape the matching tables store ("brazil",
/// "morocco", "chinese taipei"), so it compares directly against a normalized
/// team name.
#[must_use]
pub fn resolve(name: &str) -> Option<&'static str> {
    let key = normalize(name);
    if key.is_empty() {
        return None;
    }
    table().get(&key).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::{normalize, resolve};

    #[test]
    fn normalize_transliterates_lowercases_and_folds_punctuation() {
        assert_eq!(normalize("Türkiye"), "turkiye");
        assert_eq!(normalize("  Bosnia & Herzegovina  "), "bosnia herzegovina");
        assert_eq!(normalize("Côte d'Ivoire"), "cote d ivoire");
    }

    #[test]
    fn localized_names_resolve_to_the_english_canonical() {
        for (name, expected) in [
            ("brasil", "brazil"),
            ("Marruecos", "morocco"),
            ("Suiza", "switzerland"),
            ("Catar", "qatar"),
            ("Inglaterra", "england"),
            ("España", "spain"),
            ("Deutschland", "germany"),
            ("Pays-Bas", "netherlands"),
            ("Italia", "italy"),
            ("México", "mexico"),
        ] {
            assert_eq!(resolve(name), Some(expected), "{name}");
        }
    }

    #[test]
    fn english_names_resolve_to_themselves() {
        assert_eq!(resolve("Brazil"), Some("brazil"));
        assert_eq!(resolve("Morocco"), Some("morocco"));
        assert_eq!(resolve("England"), Some("england"));
    }

    #[test]
    fn unknown_names_are_none() {
        assert_eq!(resolve("generic sports feed"), None);
        assert_eq!(resolve(""), None);
        assert_eq!(resolve("   "), None);
    }

    #[test]
    fn fifa_overrides_win() {
        assert_eq!(resolve("escocia"), Some("scotland"));
        assert_eq!(resolve("Écosse"), Some("scotland"));
        assert_eq!(resolve("turkey"), Some("turkiye"));
        assert_eq!(resolve("Turquía"), Some("turkiye"));
        assert_eq!(resolve("kosovo"), Some("kosovo"));
        assert_eq!(resolve("taiwan"), Some("chinese taipei"));
        assert_eq!(resolve("Wales"), Some("wales"));
        assert_eq!(resolve("Northern Ireland"), Some("northern ireland"));
    }

    #[test]
    fn us_abbreviations_resolve() {
        for name in ["EE. UU.", "EE.UU.", "EE UU", "eeuu", "EUA", "USA"] {
            assert_eq!(resolve(name), Some("united states"), "{name}");
        }
        assert_eq!(resolve("Estados Unidos"), Some("united states"));
    }
}
