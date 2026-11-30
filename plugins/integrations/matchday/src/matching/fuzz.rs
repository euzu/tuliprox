//! Fuzzy string scores with the same semantics the matching pipeline was tuned
//! on: normalized Indel similarity times 100, plus the token-set score built on
//! top of it.
//!
//! The three scores are:
//!
//! | Score | Definition |
//! | --- | --- |
//! | [`ratio`] | `200 * LCS / (len_a + len_b)` — normalized Indel similarity |
//! | [`partial_ratio`] | the best [`ratio`] of the shorter text against equal-length windows of the longer |
//! | [`token_set_ratio`] | the best [`ratio`] among the shared-token text and the two full texts, tokens sorted |
//!
//! Inputs are already normalized by the callers (lowercase, punctuation folded
//! to spaces), so the scores here compare raw characters only.

/// The length of the longest common subsequence of two character sequences.
fn lcs_len(left: &[char], right: &[char]) -> usize {
    if left.is_empty() || right.is_empty() {
        return 0;
    }
    // Two rows are enough: the recurrence only reads the previous row.
    let mut previous = vec![0usize; right.len() + 1];
    let mut current = vec![0usize; right.len() + 1];
    for left_char in left {
        for (index, right_char) in right.iter().enumerate() {
            current[index + 1] =
                if left_char == right_char { previous[index] + 1 } else { previous[index + 1].max(current[index]) };
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// Normalized Indel similarity in `[0, 100]`.
///
/// Identical texts score 100, two empty texts score 100, and a text against an
/// empty one scores 0. This is `100 * (1 - indel_distance / (len_a + len_b))`
/// with `indel_distance = len_a + len_b - 2 * LCS`.
#[must_use]
pub fn ratio(left: &str, right: &str) -> f64 {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    ratio_chars(&left_chars, &right_chars)
}

fn ratio_chars(left: &[char], right: &[char]) -> f64 {
    if left.is_empty() && right.is_empty() {
        return 100.0;
    }
    let total = left.len() + right.len();
    200.0 * lcs_len(left, right) as f64 / total as f64
}

/// The best [`ratio`] of the shorter text against equal-length windows of the
/// longer one, in `[0, 100]`.
///
/// A text fully contained in the other scores 100. Equal-length texts score
/// their plain [`ratio`].
#[must_use]
pub fn partial_ratio(left: &str, right: &str) -> f64 {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    if left_chars.is_empty() || right_chars.is_empty() {
        return if left_chars.is_empty() && right_chars.is_empty() { 100.0 } else { 0.0 };
    }
    let (shorter, longer) =
        if left_chars.len() <= right_chars.len() { (&left_chars, &right_chars) } else { (&right_chars, &left_chars) };
    if shorter.len() == longer.len() {
        return ratio_chars(shorter, longer);
    }
    let mut best: f64 = 0.0;
    for start in 0..=(longer.len() - shorter.len()) {
        let Some(window) = longer.get(start..start + shorter.len()) else { continue };
        best = best.max(ratio_chars(shorter, window));
    }
    best
}

/// The token-set score in `[0, 100]`.
///
/// The two texts are split on whitespace. With no shared token, the score is
/// the plain [`ratio`] of the two texts. Otherwise it is the best of the
/// shared-token text against each full text, and the two full texts against
/// each other, where the tokens of each text are sorted first so word order
/// never matters.
#[must_use]
pub fn token_set_ratio(left: &str, right: &str) -> f64 {
    let left_tokens: std::collections::BTreeSet<&str> = left.split_whitespace().collect();
    let right_tokens: std::collections::BTreeSet<&str> = right.split_whitespace().collect();
    let shared: Vec<&str> = left_tokens.intersection(&right_tokens).copied().collect();
    let shared_text = shared.join(" ");
    let left_rest: Vec<&str> = left_tokens.difference(&right_tokens).copied().collect();
    let right_rest: Vec<&str> = right_tokens.difference(&left_tokens).copied().collect();
    if shared.is_empty() {
        return ratio(left, right);
    }
    let combined_left = format!("{shared_text} {}", left_rest.join(" ")).trim().to_string();
    let combined_right = format!("{shared_text} {}", right_rest.join(" ")).trim().to_string();
    ratio(&shared_text, &combined_left)
        .max(ratio(&shared_text, &combined_right))
        .max(ratio(&combined_left, &combined_right))
}

#[cfg(test)]
mod tests {
    use super::{partial_ratio, ratio, token_set_ratio};

    /// Three decimals is enough to catch a different algorithm; the exact
    /// fraction is asserted separately for the small cases.
    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 0.001, "expected {expected}, got {actual}");
    }

    #[test]
    fn ratio_is_twice_the_lcs_over_the_total_length() {
        // "abc"/"abd": LCS 2, total 6 -> 66.66...
        close(ratio("abc", "abd"), 200.0 * 2.0 / 6.0);
        // "new york mets"/"new york jets": LCS 12, total 26 -> 92.307...
        close(ratio("new york mets", "new york jets"), 200.0 * 12.0 / 26.0);
        assert_eq!(ratio("giants", "giants"), 100.0);
        assert_eq!(ratio("", ""), 100.0);
        assert_eq!(ratio("abc", ""), 0.0);
    }

    #[test]
    fn ratio_counts_characters_not_bytes() {
        // "münchen" has 7 characters; folding it to bytes would move the score.
        close(ratio("münchen", "munchen"), 200.0 * 6.0 / 14.0);
    }

    #[test]
    fn partial_ratio_rewards_a_contained_text() {
        assert_eq!(partial_ratio("new york", "new york mets"), 100.0);
        assert_eq!(partial_ratio("giants", "san francisco giants"), 100.0);
        assert_eq!(partial_ratio("new york mets", "new york"), 100.0);
        // No full window matches: the best window still shares "ab" or "bc".
        close(partial_ratio("abc", "xaxbxc"), 200.0 * 2.0 / 6.0);
        assert_eq!(partial_ratio("", ""), 100.0);
        assert_eq!(partial_ratio("abc", ""), 0.0);
    }

    #[test]
    fn token_set_ratio_matches_the_measured_values() {
        // Tampa Bay Lightning / Tampa Bay Rays = 78.3: shared "bay tampa"
        // against "bay tampa rays" (9 chars against 14).
        close(token_set_ratio("tampa bay lightning", "tampa bay rays"), 200.0 * 9.0 / 23.0);
        // New York Mets / New York Jets = 92.3: the full texts differ by one
        // letter of the nickname.
        close(token_set_ratio("new york mets", "new york jets"), 200.0 * 12.0 / 26.0);
    }

    #[test]
    fn a_token_subset_scores_one_hundred() {
        assert_eq!(token_set_ratio("indiana", "indiana hoosiers"), 100.0);
        assert_eq!(token_set_ratio("indiana hoosiers", "indiana"), 100.0);
        assert_eq!(token_set_ratio("seattle", "seattle seahawks"), 100.0);
    }

    #[test]
    fn word_order_does_not_change_the_token_set_score() {
        close(token_set_ratio("new york mets", "mets new york"), token_set_ratio("mets new york", "new york mets"));
        assert_eq!(token_set_ratio("new york mets", "mets new york"), 100.0);
    }

    #[test]
    fn disjoint_token_sets_fall_back_to_the_plain_ratio() {
        assert_eq!(token_set_ratio("abc", "def"), ratio("abc", "def"));
        assert_eq!(token_set_ratio("arizona", "boston"), ratio("arizona", "boston"));
        assert!(token_set_ratio("arizona", "boston") < 60.0);
    }

    #[test]
    fn a_shared_city_alone_clears_the_two_team_floor() {
        // The cross-league trap: the shared city is the whole score.
        let score = token_set_ratio("tampa bay lightning", "tampa bay rays");
        assert!(score >= 60.0, "{score}");
        let score = token_set_ratio("new york mets", "new york jets");
        assert!(score >= 85.0, "{score}");
    }
}
