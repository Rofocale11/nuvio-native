//! Eviction choice (§6), run synchronously when a reservation does not fit.
//!
//! Victim order:
//! 1. verified pieces never read and outside every protected range, oldest first;
//! 2. LRU among verified pieces outside protection;
//! 3. abandoned partials (no reader wanted them for `abandon_after`): cancel their
//!    requests and reset them (gen + 1).
//!
//! Hashing pieces and protected pieces are never victims (I3), with one exception:
//! when nothing above is left and the emergency slabs are taken, a critical piece of
//! an active reader evicts a verified protected piece no reader is at, ranked by
//! how little it costs (`last_resort_victim`), so a full budget cannot stop a reader.

use seedpipe_types::{PieceIdx, SlabBudget, Tick};
use smallvec::SmallVec;

use crate::api::Command;
use crate::peer::ReqState;
use crate::piece::{NO_AUX, PState};
use crate::reader::{CRIT, RState};
use crate::{NEVER, Scheduler, violation};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Victim {
    Verified(u32),
    Abandon(u32),
}

impl Scheduler {
    /// Pick a victim without changing anything (also used by the I4 check).
    pub(crate) fn choose_victim(&self, exclude: usize, now: Tick) -> Option<Victim> {
        let mut never_read: Option<(Tick, u32)> = None;
        let mut lru: Option<(Tick, u32)> = None;
        for &p in &self.resident {
            if p as usize == exclude || self.protected(p) {
                continue;
            }
            let pc = &self.pieces[p as usize];
            if pc.st != PState::Verified {
                continue;
            }
            if !pc.ever_read {
                if never_read.is_none_or(|(t, _)| pc.verified_at < t) {
                    never_read = Some((pc.verified_at, p));
                }
            } else if lru.is_none_or(|(t, _)| pc.last_access < t) {
                lru = Some((pc.last_access, p));
            }
        }
        if let Some((_, p)) = never_read.or(lru) {
            return Some(Victim::Verified(p));
        }
        let mut abandoned: Option<(Tick, u32)> = None;
        for &p in &self.partials {
            if p as usize != exclude
                && let Some(at) = self.abandon_at(p)
                && at <= now
                && abandoned.is_none_or(|(t, _)| at < t)
            {
                abandoned = Some((at, p));
            }
        }
        abandoned.map(|(_, p)| Victim::Abandon(p))
    }

    fn abandon_at(&self, p: u32) -> Option<Tick> {
        let pc = &self.pieces[p as usize];
        (pc.st == PState::Partial && pc.slabs != 0 && !self.wanted(p) && !self.protected(p))
            .then(|| pc.last_wanted.saturating_add(self.cfg.abandon_after))
    }

    /// Free one victim's memory. Returns false when there is nothing to evict.
    pub(crate) fn evict_one(
        &mut self,
        exclude: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) -> bool {
        match self.choose_victim(exclude, now) {
            Some(Victim::Verified(p)) => {
                self.evict_verified(p as usize, now, budget, out);
                true
            }
            Some(Victim::Abandon(p)) => {
                let p = p as usize;
                self.drop_piece(p, now, budget, out);
                self.stats.resets += 1;
                out.push(Command::Reset {
                    piece: PieceIdx(p as u32),
                    new_generation: self.pieces[p].generation,
                    strike: SmallVec::new(),
                });
                true
            }
            None => {
                let retry = self
                    .partials
                    .iter()
                    .copied()
                    .filter(|&p| p as usize != exclude)
                    .filter_map(|p| self.abandon_at(p))
                    .filter(|&at| at > now)
                    .min()
                    .unwrap_or(NEVER);
                self.eviction_retry_at = self.eviction_retry_at.min(retry);
                false
            }
        }
    }

    fn evict_verified(
        &mut self,
        p: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if self.pieces[p].st == PState::Hashing || self.protected(p as u32) {
            violation!(self, "I3: evicting protected or hashing piece {p}");
        }
        self.drop_piece(p, now, budget, out);
        self.stats.evictions += 1;
        out.push(Command::Evict(PieceIdx(p as u32)));
    }

    /// Last-resort victim for critical piece `p` (memory full, nothing above left,
    /// emergency slabs taken): the best-ranked verified piece, least recently used
    /// first. Never `p` or the piece an open reader is at.
    /// 0. pieces only kept behind readers (not wanted, not pinned, wholly behind
    ///    every reader that protects them);
    /// 1. pieces outside every active reader's critical range (other readers'
    ///    urgent, readahead or pinned pieces);
    /// 2. only when `p` is the piece an open reader is at: anything else, such as
    ///    a paused reader's window;
    /// 3. likewise, a paused reader's current piece, so paused readers together
    ///    cannot hold every slab while a player waits.
    ///
    /// Only open readers take victims (`critical_piece`): a paused window
    /// refetched by evicting the player's pieces would churn for as long as it
    /// stays paused.
    ///
    /// Protection is per reader and only one reader's fits in the cap, so readers
    /// together (pins, idle or paused windows) can protect all of it while the
    /// emergency slab sits with a piece that verified and stays protected. Taking
    /// one of these then is the only way to make room; the ranks keep the cost low,
    /// and a reader's current piece is never taken, so each eviction moves a reader.
    pub(crate) fn last_resort_victim(&self, p: usize) -> Option<usize> {
        self.last_resort_victim_as(p, self.head_piece(p))
    }

    fn last_resort_victim_as(&self, p: usize, head: bool) -> Option<usize> {
        let mut best: Option<(u8, Tick, u32)> = None;
        for &q in &self.resident {
            if q as usize == p {
                continue;
            }
            let Some(rank) = self.last_resort_rank(q, head) else {
                continue;
            };
            let t = self.pieces[q as usize].last_access;
            if best.is_none_or(|(r, bt, _)| (rank, t) < (r, bt)) {
                best = Some((rank, t, q));
            }
        }
        best.map(|(_, _, q)| q as usize)
    }

    /// See `last_resort_victim`: `None` if `q` is never a last-resort victim.
    pub(crate) fn last_resort_rank(&self, q: u32, head: bool) -> Option<u8> {
        if self.pieces[q as usize].st != PState::Verified {
            return None;
        }
        let active = || self.readers.iter().filter(|r| r.active());
        let at =
            |r: &crate::reader::Reader| r.ranges[CRIT].start == q && !r.ranges[CRIT].is_empty();
        if self.readers.iter().any(|r| r.st == RState::Open && at(r)) {
            return None;
        }
        if active().any(at) {
            // A paused reader's current piece: last of all, so paused readers
            // together cannot hold every slab while a player waits.
            return head.then_some(3);
        }
        if self.kept_behind_only(q) {
            Some(0)
        } else if !active().any(|r| r.ranges[CRIT].contains(&q)) {
            Some(1)
        } else {
            head.then_some(2)
        }
    }

    /// Whether `p` is the piece some open reader is at.
    fn head_piece(&self, p: usize) -> bool {
        self.readers.iter().any(|r| {
            r.st == RState::Open && !r.ranges[CRIT].is_empty() && r.ranges[CRIT].start as usize == p
        })
    }

    fn kept_behind_only(&self, p: u32) -> bool {
        let end = self.lay.piece_start(p as usize + 1).min(self.lay.total_len);
        !self.wanted(p)
            && self
                .readers
                .iter()
                .all(|r| !r.protects(p) || r.keeps_behind_only(p, end))
    }

    /// Evict last-resort victim `v` for critical piece `p` (see `reserve_slab`).
    pub(crate) fn evict_last_resort(
        &mut self,
        v: usize,
        p: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if v == p
            || self
                .last_resort_rank(v as u32, self.head_piece(p))
                .is_none()
        {
            violation!(
                self,
                "I3: last resort for {p} evicting hashing piece {v} or one a reader is at"
            );
        }
        self.drop_piece(v, now, budget, out);
        self.stats.evictions += 1;
        out.push(Command::Evict(PieceIdx(v as u32)));
    }

    /// Whether no critical piece could take a last-resort victim: `p` was refused
    /// one, and neither could the piece an active reader is at.
    pub(crate) fn last_resort_exhausted(&self, p: usize) -> bool {
        self.head_piece(p) || self.last_resort_victim_as(p, true).is_none()
    }

    /// The store evicted a piece on its own (cross-torrent pressure).
    pub(crate) fn on_evicted(&mut self, piece: PieceIdx, budget: &mut dyn SlabBudget) {
        let p = piece.usize();
        if p >= self.lay.num_pieces || self.pieces[p].st != PState::Verified {
            return;
        }
        self.stats.evictions += 1;
        let mut sink = Vec::new();
        let now = self.now;
        self.drop_piece(p, now, budget, &mut sink);
        // Verified pieces have no live requests, so nothing to tell the engine.
        debug_assert!(sink.is_empty());
    }

    /// Return a piece to Absent{gen + 1}: cancel its requests, release its slabs.
    pub(crate) fn drop_piece(
        &mut self,
        p: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let generation = self.pieces[p].generation;
        if self.pieces[p].aux != NO_AUX {
            for s in 0..self.peers.len() {
                let mut i = match &self.peers[s] {
                    Some(pr) => pr.reqs.len(),
                    None => continue,
                };
                while i > 0 {
                    i -= 1;
                    let hit = self.peers[s]
                        .as_ref()
                        .and_then(|pr| pr.reqs.get(i))
                        .is_some_and(|e| {
                            e.key.piece.usize() == p
                                && e.generation == generation
                                && e.state != ReqState::Cancelled
                        });
                    if hit {
                        self.drop_request(s, i, now, out);
                    }
                }
            }
        }
        let pc = &mut self.pieces[p];
        let slabs = pc.slabs as u32;
        if slabs > 0 {
            budget.release(slabs);
            self.reserved = self.reserved.saturating_sub(slabs as u64);
        }
        let nslabs = self.geom.slabs_in(PieceIdx(p as u32));
        for sl in self.lay.slabs_of(p, nslabs) {
            self.slab_res.set(sl, false);
        }
        for g in self.lay.blocks_of(p, pc.nblocks) {
            self.have.set(g, false);
            self.req.set(g, false);
        }
        let a = std::mem::replace(&mut pc.aux, crate::piece::NO_AUX);
        pc.nrecv = 0;
        pc.nreq = 0;
        pc.prefix = 0;
        pc.hash_upto = 0;
        pc.hash_inflight = false;
        pc.slabs = 0;
        pc.evictable = false;
        pc.ever_read = false;
        pc.st = PState::Absent;
        self.aux.release(a);
        self.bump_gen(p);
        self.pver.set(p, false);
        self.popen.set(p, true);
        if let Some(i) = self.partials.iter().position(|&x| x as usize == p) {
            self.partials.swap_remove(i);
        }
        if let Some(i) = self.resident.iter().position(|&x| x as usize == p) {
            self.resident.swap_remove(i);
        }
        self.rewind(p as u32);
        self.dirty_all = true;
        if self.critical_reservation.is_some()
            && (self.critical_reservation == Some(p) || budget.headroom() > 0)
        {
            self.critical_reservation = None;
        }
        self.normal_full = false;
        self.paused_full = false;
        self.lingering_may_free = false;
        self.behind_may_free = false;
        self.mem_blocked = false;
        self.crit_full = false;
        self.crit_short = u32::MAX;
        self.drops += 1;
        #[cfg(any(test, feature = "sim"))]
        {
            self.cap_grace = self.cap_grace.min(self.reserved);
        }
    }

    /// MarkEvictable for every resident piece whose protection changed.
    pub(crate) fn sync_evictable(&mut self, out: &mut Vec<Command>) {
        for i in 0..self.resident.len() {
            let p = self.resident[i] as usize;
            self.sync_evictable_piece(p, out);
        }
    }

    pub(crate) fn sync_evictable_piece(&mut self, p: usize, out: &mut Vec<Command>) {
        if self.pieces[p].st != PState::Verified {
            return;
        }
        let on = !self.protected(p as u32);
        if self.pieces[p].evictable != on {
            self.pieces[p].evictable = on;
            out.push(Command::MarkEvictable {
                piece: PieceIdx(p as u32),
                on,
            });
            // A new victim can unblock peers whose last fill ran out of memory.
            self.dirty_all |= on;
        }
    }
}
