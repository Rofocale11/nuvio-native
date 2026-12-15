//! Smart-ban (DESIGN §7). When a piece fails its hash, a keyed digest of every
//! block is remembered with the address of the peer that sent it. When the piece
//! later verifies, a peer whose copy of a block differs from the verified bytes
//! sent bad data and is banned ([`crate::banlist`]): this works for pieces several peers
//! contributed to (the scheduler's strike rule cannot tell them apart) and
//! survives the peer reconnecting.
//!
//! Memory: a peer id per block of each partial piece; the addresses of departed
//! peers only while some partial piece still names them; and at most
//! [`MAX_COPIES`] digests per block of at most [`MAX_SUSPECT_PIECES`] failed
//! pieces.

use std::{
    collections::{HashMap, VecDeque, hash_map::RandomState},
    hash::{BuildHasher, Hasher},
    net::SocketAddr,
};

use smallvec::SmallVec;

/// Failed pieces remembered at once; the oldest is forgotten first.
const MAX_SUSPECT_PIECES: usize = 32;
/// Departed peers past which those no partial piece names any more are
/// forgotten. Peers a partial piece still names are kept whatever the count
/// (they are bounded by its blocks), so a sender never goes unnamed.
const MAX_DEPARTED: usize = 64;
/// Failed copies remembered per block of a suspect piece: a piece that keeps
/// failing replaces a copy instead of growing. The oldest copy whose digest is
/// repeated goes first (identical copies, such as honest peers sending the
/// same correct bytes, must not push out the one differing copy that names the
/// culprit), else the oldest.
const MAX_COPIES: usize = 4;

/// One block of a failed piece: what it hashed to, and who sent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Suspect {
    pub block: u16,
    pub digest: u64,
    /// The sender's id ([`SmartBan::id`]) and whom banning it bans
    /// ([`crate::banlist::offender`]).
    pub id: u32,
    pub who: SocketAddr,
}

pub(crate) struct SmartBan {
    /// Random keys, so a peer cannot craft a bad block that digests like the
    /// good one.
    keys: RandomState,
    /// Who committed each block of each partial piece (a peer id, 0: unknown).
    senders: HashMap<u32, Box<[u32]>>,
    /// Failed pieces waiting for a verified copy, oldest first.
    suspects: VecDeque<(u32, Vec<Suspect>)>,
    /// Departed peers some partial piece names (and a few more), by id.
    departed: VecDeque<(u32, SocketAddr)>,
    /// `departed` is pruned when it reaches this length: [`MAX_DEPARTED`], or
    /// twice what survived the last prune, so pruning stays amortized.
    prune_at: usize,
}

impl SmartBan {
    pub fn new() -> Self {
        Self {
            keys: RandomState::new(),
            senders: HashMap::new(),
            suspects: VecDeque::new(),
            departed: VecDeque::new(),
            prune_at: MAX_DEPARTED,
        }
    }

    /// The id smart-ban knows a peer by (from its epoch; never 0).
    pub fn id(epoch: u64) -> u32 {
        (epoch as u32).max(1)
    }

    pub fn digest(&self, bytes: &[u8]) -> u64 {
        let mut h = self.keys.build_hasher();
        h.write(bytes);
        h.finish()
    }

    /// Peer `id` committed `block` of `piece` (which has `nblocks` blocks).
    pub fn sent(&mut self, piece: u32, block: u16, nblocks: u16, id: u32) {
        let row = self
            .senders
            .entry(piece)
            .or_insert_with(|| vec![0; usize::from(nblocks)].into_boxed_slice());
        if let Some(cell) = row.get_mut(usize::from(block)) {
            *cell = id;
        }
    }

    /// Who sent each block of `piece` (it was reset or published), forgotten here.
    pub fn take_senders(&mut self, piece: u32) -> Option<Box<[u32]>> {
        self.senders.remove(&piece)
    }

    /// A peer left: keep whom to ban for it while a partial piece names it as the
    /// sender of a block, to name it if that piece fails.
    pub fn departed(&mut self, id: u32, who: SocketAddr) {
        if !self.named(id) {
            return;
        }
        if self.departed.len() >= self.prune_at {
            let senders = &self.senders;
            self.departed
                .retain(|&(id, _)| senders.values().any(|row| row.contains(&id)));
            self.prune_at = MAX_DEPARTED.max(2 * self.departed.len());
        }
        self.departed.push_back((id, who));
    }

    /// Whether some partial piece names peer `id` as a sender.
    fn named(&self, id: u32) -> bool {
        self.senders.values().any(|row| row.contains(&id))
    }

    /// Whom to ban for a peer that left lately.
    pub fn departed_who(&self, id: u32) -> Option<SocketAddr> {
        self.departed
            .iter()
            .rev()
            .find(|(i, _)| *i == id)
            .map(|&(_, who)| who)
    }

    /// `piece` failed its hash: remember its blocks' digests and senders.
    pub fn failed(&mut self, piece: u32, blocks: Vec<Suspect>) {
        if blocks.is_empty() {
            return;
        }
        if let Some((_, known)) = self.suspects.iter_mut().find(|(p, _)| *p == piece) {
            for s in blocks {
                if known.contains(&s) {
                    continue;
                }
                let same = |k: &Suspect| k.block == s.block;
                if known
                    .iter()
                    .filter(|k| same(k))
                    .nth(MAX_COPIES - 1)
                    .is_some()
                {
                    let repeated = |(i, k): &(usize, &Suspect)| {
                        k.digest == s.digest
                            || known
                                .iter()
                                .enumerate()
                                .any(|(j, o)| j != *i && same(o) && o.digest == k.digest)
                    };
                    let evict = known
                        .iter()
                        .enumerate()
                        .filter(|(_, k)| same(k))
                        .find(repeated)
                        .or_else(|| known.iter().enumerate().find(|(_, k)| same(k)))
                        .map(|(i, _)| i);
                    if let Some(i) = evict {
                        known.remove(i);
                    }
                }
                known.push(s);
            }
            return;
        }
        if self.suspects.len() == MAX_SUSPECT_PIECES {
            self.suspects.pop_front();
        }
        self.suspects.push_back((piece, blocks));
    }

    /// Whether `piece` failed before and waits for a verified copy.
    pub fn suspected(&self, piece: u32) -> bool {
        self.suspects.iter().any(|(p, _)| *p == piece)
    }

    /// `piece` verified; `digest_of(block)` digests the verified bytes. Returns
    /// the senders (id, whom to ban) whose remembered copy of some block differs.
    pub fn verified(
        &mut self,
        piece: u32,
        digest_of: impl Fn(u16) -> Option<u64>,
    ) -> SmallVec<[(u32, SocketAddr); 2]> {
        let mut bad: SmallVec<[(u32, SocketAddr); 2]> = SmallVec::new();
        let Some(i) = self.suspects.iter().position(|(p, _)| *p == piece) else {
            return bad;
        };
        let Some((_, blocks)) = self.suspects.remove(i) else {
            return bad;
        };
        for s in blocks {
            let sender = (s.id, s.who);
            if !bad.contains(&sender) && digest_of(s.block).is_some_and(|d| d != s.digest) {
                bad.push(sender);
            }
        }
        bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, last], 6881))
    }

    #[test]
    fn bans_only_the_senders_of_bad_blocks() {
        let mut sb = SmartBan::new();
        let good = [vec![1u8; 16], vec![2u8; 16], vec![3u8; 16]];
        let mut bad = good.clone();
        bad[1][0] ^= 0xFF;
        // Three peers each sent one block; the second one's is corrupt.
        for b in 0..3u16 {
            sb.sent(7, b, 3, u32::from(b) + 1);
        }
        let senders = sb.take_senders(7).unwrap();
        assert!(sb.take_senders(7).is_none(), "forgotten once taken");
        let suspects = (0..3u16)
            .map(|b| Suspect {
                block: b,
                digest: sb.digest(&bad[usize::from(b)]),
                id: senders[usize::from(b)],
                who: ip(senders[usize::from(b)] as u8),
            })
            .collect();
        sb.failed(7, suspects);
        assert!(sb.suspected(7) && !sb.suspected(8));
        assert!(sb.verified(8, |_| Some(0)).is_empty(), "another piece");
        let verified: Vec<u64> = good.iter().map(|b| sb.digest(b)).collect();
        let banned = sb.verified(7, |b| verified.get(usize::from(b)).copied());
        assert_eq!(banned.as_slice(), &[(2, ip(2))]);
        assert!(
            sb.verified(7, |_| Some(0)).is_empty(),
            "a verified piece is judged once"
        );
    }

    #[test]
    fn digests_are_keyed_and_stable() {
        let sb = SmartBan::new();
        assert_eq!(sb.digest(b"abc"), sb.digest(b"abc"));
        assert_ne!(sb.digest(b"abc"), sb.digest(b"abd"));
    }

    #[test]
    fn suspects_and_departed_peers_are_bounded() {
        let mut sb = SmartBan::new();
        let one = |block| {
            vec![Suspect {
                block,
                digest: 1,
                id: 1,
                who: ip(1),
            }]
        };
        for p in 0..(MAX_SUSPECT_PIECES as u32 + 1) {
            sb.failed(p, one(0));
        }
        assert_eq!(sb.suspects.len(), MAX_SUSPECT_PIECES);
        assert!(sb.verified(0, |_| Some(2)).is_empty(), "the oldest went");
        assert_eq!(sb.verified(1, |_| Some(2)).as_slice(), &[(1, ip(1))]);
        // A second failure of the same piece adds to what is known.
        sb.failed(5, one(1));
        let known = |sb: &SmartBan| sb.suspects.iter().find(|(p, _)| *p == 5).unwrap().1.clone();
        assert_eq!(known(&sb).len(), 2);
        // The same copy again adds nothing; other copies of a block replace the
        // oldest past MAX_COPIES, however often the piece fails.
        sb.failed(5, one(1));
        assert_eq!(known(&sb).len(), 2);
        for n in 0..(3 * MAX_COPIES as u64) {
            let copy = Suspect {
                block: 1,
                digest: 10 + n,
                id: 2,
                who: ip(2),
            };
            sb.failed(5, vec![copy]);
        }
        let k = known(&sb);
        assert_eq!(
            k.len(),
            1 + MAX_COPIES,
            "block 0's copy and block 1's last copies"
        );
        assert!(k.iter().any(|s| s.block == 0));
        assert_eq!(k.last().unwrap().digest, 10 + 3 * MAX_COPIES as u64 - 1);
        assert_eq!(SmartBan::id(1 << 40), 1, "never 0");
    }

    #[test]
    fn identical_copies_do_not_push_out_the_differing_one() {
        let mut sb = SmartBan::new();
        let copy = |digest, id| Suspect {
            block: 0,
            digest,
            id,
            who: ip(id as u8),
        };
        // Attacker 1 poisons block 0 once; the piece then keeps failing on other
        // blocks while honest peers each send block 0's correct bytes.
        sb.failed(7, vec![copy(66, 1)]);
        for id in 2..(2 + 3 * MAX_COPIES as u32) {
            sb.failed(7, vec![copy(1, id)]);
        }
        let k = &sb.suspects.iter().find(|(p, _)| *p == 7).unwrap().1;
        assert_eq!(k.len(), MAX_COPIES);
        assert_eq!(sb.verified(7, |_| Some(1)).as_slice(), &[(1, ip(1))]);
    }

    #[test]
    fn departed_senders_stay_named_while_their_blocks_wait() {
        let mut sb = SmartBan::new();
        // Peer 1 sent a block of piece 3, then left; many peers that sent
        // nothing pending leave after it.
        sb.sent(3, 0, 2, 1);
        sb.departed(1, ip(1));
        for id in 2..=(4 * MAX_DEPARTED as u32) {
            sb.departed(id, ip(id as u8));
        }
        assert_eq!(sb.departed_who(1), Some(ip(1)), "still named by piece 3");
        assert!(sb.departed.len() <= 1, "unnamed peers are not kept");
        // Many departed senders that are all still named are all kept.
        for id in 100..(100 + 2 * MAX_DEPARTED as u32) {
            sb.sent(id, 0, 1, id);
            sb.departed(id, ip(1));
        }
        assert!((100..(100 + 2 * MAX_DEPARTED as u32)).all(|id| sb.departed_who(id).is_some()));
        // Once their pieces are resolved, senders may be forgotten.
        for id in 100..(100 + 2 * MAX_DEPARTED as u32) {
            sb.take_senders(id);
        }
        sb.take_senders(3);
        // Later departures prune them: only the senders still named stay.
        for id in 1000..(1000 + 4 * MAX_DEPARTED as u32) {
            sb.sent(9, 0, 1, id);
            sb.departed(id, ip(5));
        }
        assert_eq!(sb.departed_who(1), None);
        assert_eq!(sb.departed_who(100), None);
        assert!(sb.departed.len() <= MAX_DEPARTED);
    }
}
