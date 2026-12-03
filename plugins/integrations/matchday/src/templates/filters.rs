//! `|filter` value transforms, applied after a variable resolves.
//!
//! Filters are opt-in: `{team_name|pascal}` becomes `DetroitTigers`, and
//! chains apply left to right. Semantic variants (`_abbrev`, `_short`) stay
//! variables; filters only transform the resolved text.

use unicode_normalization::UnicodeNormalization;

/// Normalizes accents to ASCII (`é` becomes `e`). Characters with no ASCII
/// decomposition are dropped.
fn ascii_fold(value: &str) -> String { value.nfkd().filter(char::is_ascii).collect() }

/// Lowercase.
#[must_use]
pub fn lower(value: &str) -> String { value.to_lowercase() }

/// Uppercase.
#[must_use]
pub fn upper(value: &str) -> String { value.to_uppercase() }

/// Capitalize each alphabetic run: `ice hockey` becomes `Ice Hockey`,
/// `o'neill cup` becomes `O'Neill Cup`.
#[must_use]
pub fn title(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if let Some(first) = run.chars().next() {
            out.push(first.to_uppercase().next().unwrap_or(first));
            out.extend(run.chars().skip(1).flat_map(char::to_lowercase));
        }
        run.clear();
    };
    for ch in value.chars() {
        if ch.is_ascii_alphabetic() {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
            out.push(ch);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// Percent-encode every reserved character so a value survives inside a URL
/// query string.
#[must_use]
pub fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// PascalCase for channel ids: `Detroit Tigers` becomes `DetroitTigers`.
#[must_use]
pub fn pascal(value: &str) -> String { per_side(pascal_one)(value) }

/// URL/identifier slug: `St. Louis Cardinals` becomes `st-louis-cardinals`.
#[must_use]
pub fn slug(value: &str) -> String { per_side(slug_one)(value) }

fn pascal_one(value: &str) -> String {
    ascii_fold(value)
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase())
                }
                None => String::new(),
            }
        })
        .collect()
}

fn slug_one(value: &str) -> String {
    let folded = ascii_fold(value).to_lowercase();
    folded.split(|ch: char| !ch.is_ascii_alphanumeric()).filter(|word| !word.is_empty()).collect::<Vec<_>>().join("-")
}

/// Runs a path transform over each side of a `/`-joined pairing, rejoining
/// with `+` so a doubles pairing keeps its two competitors apart.
fn per_side(transform: fn(&str) -> String) -> impl Fn(&str) -> String {
    move |value: &str| value.split('/').map(transform).filter(|side| !side.is_empty()).collect::<Vec<_>>().join("+")
}

/// The `|filter` registry.
#[must_use]
pub fn apply(name: &str, value: &str) -> Option<String> {
    Some(match name {
        "urlencode" | "url" => urlencode(value),
        "lower" => lower(value),
        "upper" => upper(value),
        "title" => title(value),
        "pascal" => pascal(value),
        "slug" => slug(value),
        _ => return None,
    })
}

/// Every filter name the engine accepts.
pub const NAMES: &[&str] = &["urlencode", "url", "lower", "upper", "title", "pascal", "slug"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_filters() {
        assert_eq!(lower("DET"), "det");
        assert_eq!(upper("Detroit Tigers"), "DETROIT TIGERS");
        assert_eq!(title("ice hockey"), "Ice Hockey");
        assert_eq!(title("o'neill cup"), "O'Neill Cup");
    }

    #[test]
    fn pascal_and_slug_fold_accents() {
        assert_eq!(pascal("Detroit Tigers"), "DetroitTigers");
        assert_eq!(pascal("D.C. United"), "DCUnited");
        assert_eq!(pascal("Atlético Madrid"), "AtleticoMadrid");
        assert_eq!(slug("St. Louis Cardinals"), "st-louis-cardinals");
        assert_eq!(slug("Atlético  Madrid!"), "atletico-madrid");
    }

    #[test]
    fn a_pairing_keeps_its_two_sides() {
        assert_eq!(pascal("Isabelle Haverlag / Nika Radisic"), "IsabelleHaverlag+NikaRadisic");
        assert_eq!(pascal("Hugo Nys / Edouard Roger-Vasselin"), "HugoNys+EdouardRogerVasselin");
        assert_eq!(slug("Serena Williams / Venus Williams"), "serena-williams+venus-williams");
        assert_eq!(pascal("Constantin Frantzén / Robin Haase"), "ConstantinFrantzen+RobinHaase");
        assert_eq!(pascal("Serena Williams"), "SerenaWilliams");
        assert_eq!(pascal("Nys / "), "Nys");
        assert_eq!(slug("/ Radisic"), "radisic");
    }

    #[test]
    fn urlencode_encodes_reserved_characters() {
        assert_eq!(urlencode("Pit Stop & Podium"), "Pit%20Stop%20%26%20Podium");
        assert_eq!(urlencode("Emilia Romagna Grand Prix"), "Emilia%20Romagna%20Grand%20Prix");
        assert_eq!(urlencode("a/b?c=d"), "a%2Fb%3Fc%3Dd");
        assert_eq!(urlencode(""), "");
        assert_eq!(apply("URLENCODE", "A B"), None, "filter lookup is case-insensitive at the caller");
    }

    #[test]
    fn unknown_filters_are_not_transforms() {
        assert_eq!(apply("nope", "x"), None);
    }
}
