/// A set of index positions, one bit per position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionSet {
    words: Vec<u64>,
}

const WORD_BITS: usize = 64;

impl PositionSet {
    pub fn insert(&mut self, position: usize) {
        let word = position / WORD_BITS;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1 << (position % WORD_BITS);
    }

    #[must_use]
    pub fn contains(&self, position: usize) -> bool {
        self.words.get(position / WORD_BITS).is_some_and(|word| word & (1 << (position % WORD_BITS)) != 0)
    }

    /// The positions in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(index, word)| {
            (0..WORD_BITS).filter(move |bit| word & (1 << bit) != 0).map(move |bit| index * WORD_BITS + bit)
        })
    }
}

impl Extend<usize> for PositionSet {
    fn extend<I: IntoIterator<Item = usize>>(&mut self, positions: I) {
        for position in positions {
            self.insert(position);
        }
    }
}

impl FromIterator<usize> for PositionSet {
    fn from_iter<I: IntoIterator<Item = usize>>(positions: I) -> Self {
        let mut set = Self::default();
        set.extend(positions);
        set
    }
}

impl<const N: usize> From<[usize; N]> for PositionSet {
    fn from(positions: [usize; N]) -> Self { positions.into_iter().collect() }
}

#[cfg(test)]
mod tests {
    use super::PositionSet;

    #[test]
    fn holds_positions_across_word_borders_in_order() {
        let set = PositionSet::from([200, 64, 0, 63, 64]);
        assert_eq!(set.iter().collect::<Vec<_>>(), [0, 63, 64, 200]);
        assert!(set.contains(63) && set.contains(200));
        assert!(!set.contains(1) && !set.contains(201) && !set.contains(100_000));
    }
}
