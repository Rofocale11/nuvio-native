//! Per-piece and per-block bookkeeping.
//!
//! Block-level state lives in global bitsets (`have`, `req`) indexed by a dense
//! global block index, so the fill can scan 64 blocks per word. Counters that only
//! matter while a piece is being downloaded (requests per block, contributors) live in
//! a [`PieceAux`] taken from a pool when the piece becomes Partial and returned when it
//! verifies or resets, so steady-state scheduling allocates nothing.

use std::ops::Range;

use seedpipe_types::{BLOCK_LEN, BlockKey, Gen, Geometry, PeerSlot, PieceIdx, Tick};
use smallvec::SmallVec;

/// Marks a piece without an aux record.
pub(crate) const NO_AUX: u32 = u32::MAX;

/// Most requests (live or timed out) one block may have open at once, across peers.
/// Bounds duplicates and timeout reassignments; the counters are u8.
pub(crate) const MAX_OPEN: u8 = 6;
/// Mixed hash failures in a row after which a piece is on parole (one sender per
/// generation). One is not enough: a single failure is usually one bad block
/// among many honest ones, and fetching a large piece from one peer is slow.
pub(crate) const SOLO_AFTER: u8 = 2;
/// Parole generations a slot's peers may take over and then lose (stop, be
/// taken over, disconnect, or fail the hash) before the slot takes over no
/// more for that piece (`Piece::outpaced`). No peer takes it over once its
/// origin lost that many either, counted when a peer disconnects or its
/// generation fails (`Scheduler::parole_lost`).
pub(crate) const TAKEOVER_LOSSES: u8 = 2;

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum PState {
    /// Nothing requested or received in this generation.
    Absent,
    /// Some blocks requested or received.
    Partial,
    /// Every block received; the final hash job is pending. Never evicted.
    Hashing,
    /// Verified and published (evictable when outside every protected range).
    Verified,
}

#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub generation: Gen,
    pub st: PState,
    /// Verified and marked evictable towards the store (MarkEvictable on).
    pub evictable: bool,
    pub nblocks: u16,
    /// Blocks received in this generation.
    pub nrecv: u16,
    /// Blocks not received that have at least one live request.
    pub nreq: u16,
    /// Contiguous received blocks from the start (the hashable prefix).
    pub prefix: u16,
    /// Bytes hashed so far.
    pub hash_upto: u32,
    pub hash_inflight: bool,
    /// Slabs reserved against the budget.
    pub slabs: u16,
    pub aux: u32,
    /// Last time some reader wanted this piece (for abandoning partials).
    pub last_wanted: Tick,
    pub verified_at: Tick,
    /// Last time a reader's position passed through it (LRU).
    pub last_access: Tick,
    pub ever_read: bool,
    /// Hash failures in a row of generations several peers sent blocks of
    /// (counted until the piece verifies; a sole sender's failure leaves it as
    /// is). From [`SOLO_AFTER`] on the piece is on parole: each generation is
    /// fetched from one peer (`Scheduler::solo_blocked`).
    pub mixed_fails: u8,
    /// Parole turn order (DESIGN §7): peers that stopped while owning a
    /// generation of this piece or were blamed for a failed one, the most
    /// recent last. The next owner is an able holder with the earliest turn, a
    /// peer not listed first, so every holder gets a turn whatever another does.
    /// Cleared when the piece verifies.
    pub passed: SmallVec<[PeerSlot; 2]>,
    /// When the first peer joined `passed` (0: none yet). A peer that connects
    /// later comes after every peer that was there (`Scheduler::parole_turn`).
    pub turns_since: Tick,
    /// The holder that took this parole piece over from a much slower owner:
    /// the generation was restarted for it, and it is named owner at its first
    /// request (`Scheduler::solo_blocked`).
    pub heir: Option<PeerSlot>,
    /// Slots whose peers took a parole generation of this piece over and lost
    /// it (stopped, were taken over themselves, disconnected, or sent a
    /// generation that failed), with how often. From [`TAKEOVER_LOSSES`] on
    /// the slot takes over no more, whoever is in it: a peer that leaves and
    /// reconnects lands in the lowest free slot, its own, from any address.
    /// Cleared when the piece verifies.
    pub outpaced: SmallVec<[(PeerSlot, u8); 2]>,
    /// Generation that was last published (invariant I2).
    #[cfg(any(test, feature = "sim"))]
    pub published: Option<Gen>,
}

impl Piece {
    /// On parole: each generation comes from one peer (see `mixed_fails`).
    pub fn solo(&self) -> bool {
        self.mixed_fails >= SOLO_AFTER
    }

    pub fn new(nblocks: u16) -> Self {
        Self {
            generation: Gen(0),
            st: PState::Absent,
            evictable: false,
            nblocks,
            nrecv: 0,
            nreq: 0,
            prefix: 0,
            hash_upto: 0,
            hash_inflight: false,
            slabs: 0,
            aux: NO_AUX,
            last_wanted: 0,
            verified_at: 0,
            last_access: 0,
            ever_read: false,
            mixed_fails: 0,
            passed: SmallVec::new(),
            turns_since: 0,
            heir: None,
            outpaced: SmallVec::new(),
            #[cfg(any(test, feature = "sim"))]
            published: None,
        }
    }

    /// Blocks neither received nor requested.
    pub fn open(&self) -> u16 {
        self.nblocks
            .saturating_sub(self.nrecv)
            .saturating_sub(self.nreq)
    }

    /// Whether the fill may pick blocks from this piece.
    pub fn downloadable(&self) -> bool {
        matches!(self.st, PState::Absent | PState::Partial)
    }
}

/// Request counters of one block of the current generation.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockAux {
    /// Live requests (on the wire or queued, not timed out, not cancelled).
    pub live: u8,
    /// Live plus timed-out requests (a late arrival is still accepted).
    pub open: u8,
    /// Every entry in some peer's list, cancelled ones included (I7 fast path).
    pub entries: u8,
}

#[derive(Debug)]
pub(crate) struct PieceAux {
    pub blocks: Vec<BlockAux>,
    /// Peers that delivered at least one block of this generation (strikes on failure).
    pub contrib: SmallVec<[PeerSlot; 8]>,
    /// A contributor's connection is gone, so its slot can no longer identify it.
    pub departed_contributor: bool,
    /// On parole: the one peer this generation is fetched from now, named by
    /// the scheduler at its first request (`Scheduler::solo_blocked`); `None`
    /// once it stopped, until the next owner's first request.
    pub owner: Option<PeerSlot>,
    /// Every owner of this generation, in the order they were named, and how
    /// each one's ownership ended (blame on failure).
    pub owners: SmallVec<[crate::parole::Owner; 2]>,
}

/// Pool of aux records, reused across pieces.
#[derive(Debug, Default)]
pub(crate) struct AuxPool {
    pub items: Vec<PieceAux>,
    free: Vec<u32>,
    bpp: usize,
}

impl AuxPool {
    pub fn new(bpp: usize) -> Self {
        Self {
            items: Vec::new(),
            free: Vec::new(),
            bpp,
        }
    }

    pub fn alloc(&mut self) -> u32 {
        if let Some(i) = self.free.pop() {
            return i;
        }
        // Warm-up only: once the pool has as many records as pieces in flight, every
        // later alloc is a free-list pop.
        self.items.push(PieceAux {
            blocks: vec![BlockAux::default(); self.bpp],
            contrib: SmallVec::new(),
            departed_contributor: false,
            owner: None,
            owners: SmallVec::new(),
        });
        (self.items.len() - 1) as u32
    }

    pub fn release(&mut self, i: u32) {
        if let Some(a) = self.items.get_mut(i as usize) {
            a.blocks.iter_mut().for_each(|b| *b = BlockAux::default());
            a.contrib.clear();
            a.departed_contributor = false;
            a.owner = None;
            a.owners.clear();
            self.free.push(i);
        }
    }

    pub fn get(&self, i: u32) -> Option<&PieceAux> {
        self.items.get(i as usize)
    }

    pub fn get_mut(&mut self, i: u32) -> Option<&mut PieceAux> {
        self.items.get_mut(i as usize)
    }
}

/// Dense indexing of blocks and slabs.
///
/// Global block index = piece * blocks_per_piece + block. Only the last piece can be
/// short, so the index has no holes and `have | req` scans need no masking.
#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub bpp: usize,
    pub spp: usize,
    pub num_pieces: usize,
    pub total_blocks: usize,
    pub total_slabs: usize,
    pub piece_len: u64,
    pub total_len: u64,
}

impl Layout {
    pub fn new(g: &Geometry) -> Self {
        let n = g.num_pieces() as usize;
        let bpp = g.blocks_in(PieceIdx(0)) as usize;
        let spp = g.slabs_in(PieceIdx(0)) as usize;
        let last = PieceIdx(g.num_pieces().saturating_sub(1));
        let total_blocks = (n - 1) * bpp + g.blocks_in(last) as usize;
        let total_slabs = (n - 1) * spp + g.slabs_in(last) as usize;
        Self {
            bpp,
            spp,
            num_pieces: n,
            total_blocks,
            total_slabs,
            piece_len: g.piece_len() as u64,
            total_len: g.total_len(),
        }
    }

    pub fn gblock(&self, k: BlockKey) -> usize {
        k.piece.usize() * self.bpp + k.block as usize
    }

    pub fn key(&self, g: usize) -> BlockKey {
        BlockKey {
            piece: PieceIdx((g / self.bpp) as u32),
            block: (g % self.bpp) as u16,
        }
    }

    pub fn piece_of(&self, g: usize) -> usize {
        g / self.bpp
    }

    /// Global block range of piece `p` with `nblocks` blocks.
    pub fn blocks_of(&self, p: usize, nblocks: u16) -> Range<usize> {
        p * self.bpp..p * self.bpp + nblocks as usize
    }

    pub fn gslab(&self, k: BlockKey) -> usize {
        k.piece.usize() * self.spp + Geometry::slab_of(k.block) as usize
    }

    pub fn slabs_of(&self, p: usize, nslabs: u16) -> Range<usize> {
        p * self.spp..p * self.spp + nslabs as usize
    }

    /// Absolute byte offset where a block starts.
    pub fn offset(&self, g: usize) -> u64 {
        let k = self.key(g);
        k.piece.0 as u64 * self.piece_len + k.block as u64 * BLOCK_LEN as u64
    }

    pub fn piece_start(&self, p: usize) -> u64 {
        p as u64 * self.piece_len
    }

    /// Index of the piece after the one holding byte `off - 1` (exclusive piece end of
    /// the range `[.., off)`).
    pub fn piece_end_for(&self, off: u64) -> u32 {
        if off == 0 {
            0
        } else {
            ((off - 1) / self.piece_len + 1) as u32
        }
    }

    /// Pieces overlapping `[start, end)`, clipped to the torrent.
    pub fn pieces_in(&self, start: u64, end: u64) -> Range<u32> {
        let end = end.min(self.total_len);
        if end <= start {
            return 0..0;
        }
        (start / self.piece_len) as u32..self.piece_end_for(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_dense() {
        let g =
            Geometry::new(64 * 1024, &[64 * 1024 * 2 + 20_000]).unwrap_or_else(|_| unreachable!());
        let l = Layout::new(&g);
        assert_eq!(l.bpp, 4);
        assert_eq!(l.total_blocks, 4 + 4 + 2);
        assert_eq!(l.total_slabs, 3);
        let k = BlockKey::new(2, 1);
        assert_eq!(l.key(l.gblock(k)), k);
        assert_eq!(l.pieces_in(0, 1), 0..1);
        assert_eq!(l.pieces_in(64 * 1024, 64 * 1024 + 1), 1..2);
        assert_eq!(l.piece_end_for(64 * 1024), 1);
    }

    #[test]
    fn aux_pool_reuses() {
        let mut p = AuxPool::new(4);
        let a = p.alloc();
        if let Some(x) = p.get_mut(a) {
            x.blocks[0].live = 3;
        }
        p.release(a);
        let b = p.alloc();
        assert_eq!(a, b);
        assert_eq!(p.get(b).map(|x| x.blocks[0].live), Some(0));
    }
}
