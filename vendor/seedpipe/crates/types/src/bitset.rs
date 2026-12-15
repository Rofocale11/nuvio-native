use std::ops::Range;

/// Fixed-size bitset over `u64` words.
///
/// The scheduler's hot path asks "first block in this range that nobody has requested
/// and this peer has", which is one word-wise expression per 64 blocks:
/// see [`BitSet::first_in`].
#[derive(Clone, PartialEq, Eq, Default)]
pub struct BitSet {
    words: Vec<u64>,
    len: usize,
}

impl std::fmt::Debug for BitSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BitSet({}/{})", self.count_ones(), self.len)
    }
}

impl BitSet {
    pub fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    pub fn full(len: usize) -> Self {
        let mut s = Self {
            words: vec![u64::MAX; len.div_ceil(64)],
            len,
        };
        s.trim();
        s
    }

    fn trim(&mut self) {
        let rem = self.len % 64;
        if rem != 0
            && let Some(last) = self.words.last_mut()
        {
            *last &= (1u64 << rem) - 1;
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn words(&self) -> &[u64] {
        &self.words
    }

    /// Out-of-range indexes read as `false`.
    pub fn get(&self, i: usize) -> bool {
        i < self.len && (self.words[i / 64] >> (i % 64)) & 1 == 1
    }

    /// Returns the previous value. Out-of-range indexes are ignored (return false).
    pub fn set(&mut self, i: usize, v: bool) -> bool {
        if i >= self.len {
            return false;
        }
        let w = &mut self.words[i / 64];
        let bit = 1u64 << (i % 64);
        let old = *w & bit != 0;
        if v {
            *w |= bit
        } else {
            *w &= !bit
        }
        old
    }

    pub fn set_range(&mut self, r: Range<usize>, v: bool) {
        let end = r.end.min(self.len);
        for i in r.start..end {
            self.set(i, v);
        }
    }

    pub fn clear(&mut self) {
        self.words.iter_mut().for_each(|w| *w = 0);
    }

    pub fn count_ones(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn count_ones_in(&self, r: Range<usize>) -> usize {
        // Small ranges are common (one piece's blocks); keep it simple and exact.
        let end = r.end.min(self.len);
        if r.start >= end {
            return 0;
        }
        let mut n = 0;
        let mut i = r.start;
        while i < end {
            let wi = i / 64;
            let lo = i % 64;
            let hi = ((wi + 1) * 64).min(end) - wi * 64;
            let mask = mask_bits(lo, hi);
            n += (self.words[wi] & mask).count_ones() as usize;
            i = wi * 64 + hi;
        }
        n
    }

    pub fn all(&self) -> bool {
        self.count_ones() == self.len
    }

    pub fn any(&self) -> bool {
        self.words.iter().any(|&w| w != 0)
    }

    /// Lowest index `i` in `r` whose bit is set in `candidates(word_index)`.
    ///
    /// `candidates` gets a word index and returns the candidate bits of that word,
    /// typically `!(have | requested) & peer_has`. Bits beyond the range are masked
    /// off here, so callers don't need to care about range edges.
    pub fn first_in(
        &self,
        r: Range<usize>,
        mut candidates: impl FnMut(usize) -> u64,
    ) -> Option<usize> {
        let end = r.end.min(self.len);
        let mut i = r.start;
        while i < end {
            let wi = i / 64;
            let lo = i % 64;
            let hi = ((wi + 1) * 64).min(end) - wi * 64;
            let bits = candidates(wi) & mask_bits(lo, hi);
            if bits != 0 {
                return Some(wi * 64 + bits.trailing_zeros() as usize);
            }
            i = wi * 64 + hi;
        }
        None
    }

    /// First zero bit in `r`.
    pub fn first_zero_in(&self, r: Range<usize>) -> Option<usize> {
        self.first_in(r, |wi| !self.words[wi])
    }

    /// First set bit in `r`.
    pub fn first_one_in(&self, r: Range<usize>) -> Option<usize> {
        self.first_in(r, |wi| self.words[wi])
    }

    pub fn iter_ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(wi, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                Some(wi * 64 + b)
            })
        })
    }

    /// `self |= other` (lengths must match; extra bits are ignored).
    pub fn union_with(&mut self, other: &BitSet) {
        for (a, b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= *b;
        }
        self.trim();
    }
}

/// Bits `lo..hi` of a word (`hi <= 64`).
const fn mask_bits(lo: usize, hi: usize) -> u64 {
    let upper = if hi >= 64 { u64::MAX } else { (1u64 << hi) - 1 };
    upper & !((1u64 << lo) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn basics() {
        let mut s = BitSet::new(130);
        assert!(!s.get(5));
        assert!(!s.set(5, true));
        assert!(s.set(5, true));
        assert!(s.get(5));
        s.set(129, true);
        s.set(130, true); // ignored
        assert_eq!(s.count_ones(), 2);
        assert_eq!(s.iter_ones().collect::<Vec<_>>(), vec![5, 129]);
        assert_eq!(s.first_one_in(6..130), Some(129));
        assert_eq!(s.first_zero_in(5..7), Some(6));
        assert_eq!(BitSet::full(70).count_ones(), 70);
        assert!(BitSet::full(70).all());
    }

    #[test]
    fn masks() {
        assert_eq!(mask_bits(0, 64), u64::MAX);
        assert_eq!(mask_bits(0, 1), 1);
        assert_eq!(mask_bits(63, 64), 1 << 63);
        assert_eq!(mask_bits(4, 8), 0xF0);
    }

    proptest! {
        // first_in / counts agree with a naive Vec<bool> model.
        #[test]
        fn matches_naive_model(
            len in 1usize..300,
            a_bits in prop::collection::vec(any::<bool>(), 300),
            b_bits in prop::collection::vec(any::<bool>(), 300),
            start in 0usize..300,
            span in 0usize..300,
        ) {
            let mut a = BitSet::new(len);
            let mut b = BitSet::new(len);
            for i in 0..len { a.set(i, a_bits[i]); b.set(i, b_bits[i]); }
            let end = (start + span).min(len);
            let start = start.min(end);

            let want = (start..end).find(|&i| !a_bits[i] && b_bits[i]);
            let got = a.first_in(start..end, |wi| !a.words()[wi] & b.words()[wi]);
            prop_assert_eq!(got, want);

            let want_count = (start..end).filter(|&i| a_bits[i]).count();
            prop_assert_eq!(a.count_ones_in(start..end), want_count);
            prop_assert_eq!(a.first_zero_in(start..end), (start..end).find(|&i| !a_bits[i]));
            prop_assert_eq!(a.iter_ones().collect::<Vec<_>>(), (0..len).filter(|&i| a_bits[i]).collect::<Vec<_>>());
        }
    }
}
