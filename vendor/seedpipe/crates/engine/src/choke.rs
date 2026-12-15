//! Upload slots (DESIGN §7): every [`RECHOKE_EVERY`] the regular slots go to the
//! interested peers that sent us the most since the last rechoke (reciprocity),
//! and one optimistic slot rotates every [`OPTIMISTIC_EVERY`] among the other
//! interested peers, so a newcomer gets the chance to show what it can send.
//! Between rechokes a freed slot goes to the best candidate at once.

use seedpipe_types::{Tick, ticks};
use smallvec::SmallVec;

/// Regular (reciprocal) upload slots; the optimistic slot comes on top.
pub(crate) const UPLOAD_SLOTS: usize = 4;
pub(crate) const RECHOKE_EVERY: Tick = ticks::secs(10);
pub(crate) const OPTIMISTIC_EVERY: Tick = ticks::secs(30);

/// One connected peer as the choker sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Cand {
    pub slot: usize,
    /// Interested in us and not being disconnected.
    pub eligible: bool,
    /// Payload it sent us since the last rechoke.
    pub received: u64,
    /// We unchoke it now.
    pub unchoked: bool,
}

/// The regular slots: up to `slots` eligible peers, most received first (ties:
/// the ones unchoked now, so equal peers do not churn, then the lower slot).
pub(crate) fn regular(cands: &[Cand], slots: usize) -> SmallVec<[usize; UPLOAD_SLOTS]> {
    let mut ranked: SmallVec<[&Cand; 16]> = cands.iter().filter(|c| c.eligible).collect();
    ranked.sort_by(|a, b| {
        b.received
            .cmp(&a.received)
            .then(b.unchoked.cmp(&a.unchoked))
            .then(a.slot.cmp(&b.slot))
    });
    ranked.iter().take(slots).map(|c| c.slot).collect()
}

/// The next optimistic peer: the first eligible peer after slot `after` (round
/// robin, wrapping) that holds no regular slot.
pub(crate) fn next_optimistic(cands: &[Cand], regular: &[usize], after: usize) -> Option<usize> {
    let mut pool: SmallVec<[usize; 16]> = cands
        .iter()
        .filter(|c| c.eligible && !regular.contains(&c.slot))
        .map(|c| c.slot)
        .collect();
    pool.sort_unstable();
    pool.iter()
        .copied()
        .find(|&s| s > after)
        .or_else(|| pool.first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(slot: usize, received: u64, unchoked: bool) -> Cand {
        Cand {
            slot,
            eligible: true,
            received,
            unchoked,
        }
    }

    #[test]
    fn regular_slots_go_to_the_best_uploaders() {
        let mut cands = vec![
            cand(0, 10, true),
            cand(1, 500, false),
            cand(2, 0, true),
            cand(3, 300, false),
            cand(4, 200, false),
            cand(5, 100, true),
            cand(6, 900, false),
        ];
        cands[6].eligible = false;
        let got = regular(&cands, UPLOAD_SLOTS);
        assert_eq!(got.as_slice(), &[1, 3, 4, 5], "not interested: no slot");
        // Equal rates: the unchoked peers keep theirs.
        let flat = [
            cand(0, 0, false),
            cand(1, 0, true),
            cand(2, 0, false),
            cand(3, 0, true),
        ];
        assert_eq!(regular(&flat, 2).as_slice(), &[1, 3]);
    }

    #[test]
    fn optimistic_slot_rotates_over_the_rest() {
        let cands: Vec<Cand> = (0..7).map(|s| cand(s, 0, false)).collect();
        let reg = [1, 4];
        let mut seen = Vec::new();
        let mut at = usize::MAX;
        for _ in 0..6 {
            let next = next_optimistic(&cands, &reg, at).unwrap_or(99);
            seen.push(next);
            at = next;
        }
        // usize::MAX wraps to the first; regular peers are skipped.
        assert_eq!(seen, vec![0, 2, 3, 5, 6, 0]);
        assert_eq!(next_optimistic(&cands[..2], &[0, 1], 0), None);
    }
}
