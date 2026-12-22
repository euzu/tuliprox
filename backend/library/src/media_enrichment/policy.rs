/// Source-neutral policy for fill-only media fact enrichment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingFactEnrichmentPolicy {
    missing_facts_enabled: bool,
    tmdb_rating_enabled: bool,
}

impl MissingFactEnrichmentPolicy {
    /// Builds a missing-fact policy from an already translated boundary decision.
    pub fn fill_missing(enabled: bool) -> Self { Self { missing_facts_enabled: enabled, tmdb_rating_enabled: false } }

    /// Enables TMDB lookups for a missing `TMDB` rating even when id and release date exist.
    pub fn with_tmdb_rating(mut self, enabled: bool) -> Self {
        self.tmdb_rating_enabled = enabled;
        self
    }

    /// Returns true when at least one supported fact family is missing and the policy is enabled.
    pub fn should_resolve_missing_facts(
        &self,
        missing_tmdb_id: bool,
        missing_release_date: bool,
        missing_tmdb_rating: bool,
        missing_genre: bool,
    ) -> bool {
        (self.missing_facts_enabled && (missing_tmdb_id || missing_release_date || missing_genre))
            || (self.tmdb_rating_enabled && missing_tmdb_rating)
    }

    /// Returns true when the local parsed-title supplier may contribute temporal facts.
    pub fn should_try_parsed_title_supplier(&self, missing_release_date: bool) -> bool {
        self.missing_facts_enabled && missing_release_date
    }

    /// Returns true when the TMDB supplier may contribute identity, temporal, genre, or rating facts.
    pub fn should_try_tmdb_supplier(
        &self,
        missing_tmdb_id: bool,
        missing_release_date: bool,
        missing_tmdb_rating: bool,
        missing_genre: bool,
    ) -> bool {
        self.should_resolve_missing_facts(missing_tmdb_id, missing_release_date, missing_tmdb_rating, missing_genre)
    }

    /// Returns whether calls to the TMDB supplier are allowed by the policy.
    pub fn tmdb_supplier_enabled(&self) -> bool { self.missing_facts_enabled || self.tmdb_rating_enabled }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disables_missing_fact_resolution_when_policy_is_off() {
        let policy = MissingFactEnrichmentPolicy::fill_missing(false);

        assert!(!policy.should_resolve_missing_facts(true, true, true, true));
        assert!(!policy.should_try_parsed_title_supplier(true));
        assert!(!policy.should_try_tmdb_supplier(true, true, true, true));
    }

    #[test]
    fn allows_suppliers_only_for_missing_fact_families() {
        let policy = MissingFactEnrichmentPolicy::fill_missing(true);

        assert!(policy.should_resolve_missing_facts(true, false, false, false));
        assert!(policy.should_resolve_missing_facts(false, true, false, false));
        assert!(!policy.should_resolve_missing_facts(false, false, true, false));
        assert!(policy.should_try_parsed_title_supplier(true));
        assert!(!policy.should_try_parsed_title_supplier(false));
        assert!(policy.should_try_tmdb_supplier(true, false, false, false));
        assert!(policy.should_try_tmdb_supplier(false, true, false, false));
        assert!(!policy.should_try_tmdb_supplier(false, false, true, false));

        let with_rating = MissingFactEnrichmentPolicy::fill_missing(false).with_tmdb_rating(true);
        assert!(with_rating.should_resolve_missing_facts(false, false, true, false));
        assert!(!with_rating.should_resolve_missing_facts(true, true, false, false));
        assert!(!with_rating.should_try_parsed_title_supplier(true));
        assert!(with_rating.should_try_tmdb_supplier(false, false, true, false));
        assert!(!with_rating.should_try_tmdb_supplier(false, false, false, false));
    }

    #[test]
    fn allows_lookup_for_missing_genre_like_a_missing_release_date() {
        let policy = MissingFactEnrichmentPolicy::fill_missing(true);
        assert!(policy.should_resolve_missing_facts(false, false, false, true));
        assert!(policy.should_try_tmdb_supplier(false, false, false, true));
        assert!(!policy.should_resolve_missing_facts(false, false, false, false));
        assert!(!policy.should_try_tmdb_supplier(false, false, false, false));

        // Genre rides the missing-facts family, not the rating switch.
        let rating_only = MissingFactEnrichmentPolicy::fill_missing(false).with_tmdb_rating(true);
        assert!(!rating_only.should_resolve_missing_facts(false, false, false, true));
        assert!(!rating_only.should_try_tmdb_supplier(false, false, false, true));

        let off = MissingFactEnrichmentPolicy::fill_missing(false);
        assert!(!off.should_resolve_missing_facts(false, false, false, true));
        assert!(!off.should_try_tmdb_supplier(false, false, false, true));
    }
}
