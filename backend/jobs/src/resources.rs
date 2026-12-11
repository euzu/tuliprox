use std::collections::BTreeSet;

/// What a job touches, and so what it must not run beside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResources {
    /// Runs alone: nothing else in the lane runs while it does, and it waits
    /// for everything running to finish.
    Exclusive,
    /// Runs beside any job whose set is disjoint from this one. An empty set
    /// conflicts with nothing; only the lane's parallel limit applies.
    Shared(BTreeSet<String>),
}

impl Default for JobResources {
    fn default() -> Self { Self::Shared(BTreeSet::new()) }
}

impl JobResources {
    /// A shared set of the given keys.
    pub fn keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Shared(keys.into_iter().map(Into::into).collect())
    }

    /// Whether two jobs holding these may not run at the same time.
    #[must_use]
    pub fn conflicts_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Exclusive, _) | (_, Self::Exclusive) => true,
            (Self::Shared(left), Self::Shared(right)) => !left.is_disjoint(right),
        }
    }

    #[must_use]
    pub const fn is_exclusive(&self) -> bool { matches!(self, Self::Exclusive) }

    /// The keys, for reporting; empty for an exclusive job.
    #[must_use]
    pub fn key_list(&self) -> Vec<String> {
        match self {
            Self::Exclusive => Vec::new(),
            Self::Shared(keys) => keys.iter().cloned().collect(),
        }
    }

    pub(crate) fn from_parts(exclusive: bool, keys: Vec<String>) -> Self {
        if exclusive {
            Self::Exclusive
        } else {
            Self::Shared(keys.into_iter().collect())
        }
    }
}
