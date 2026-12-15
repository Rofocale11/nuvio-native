//! Invariants I1–I8 of docs/DESIGN.md §13.2, plus internal consistency of the
//! counters. Test and sim builds only; this walks everything and is slow on purpose.
//!
//! Some invariants are about actions (an eviction of a protected piece, a request
//! beyond depth): those are recorded when they happen (`violation!`) and reported here.

use seedpipe_types::{SLAB_LEN, SlabBudget};

use crate::Scheduler;
use crate::api::Violation;
use crate::peer::ReqState;
use crate::piece::{MAX_OPEN, NO_AUX, PState};
use crate::reader::{CRIT, RA, RState, URG};

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {{
        // Bind first: `!$cond` on a float comparison trips neg_cmp_op_on_partial_ord.
        let ok: bool = $cond;
        if !ok {
            return Err(Violation(format!($($arg)*)));
        }
    }};
}

impl Scheduler {
    pub(crate) fn check_all(&self, budget: &dyn SlabBudget) -> Result<(), Violation> {
        if let Some(v) = &self.violation {
            return Err(Violation(v.clone()));
        }
        self.check_counters()?;
        self.check_memory()?;
        self.check_pieces()?;
        self.check_peers()?;
        self.check_liveness(budget)?;
        // I8: duplicate bytes never exceed the burst plus what the bucket refilled.
        ensure!(
            self.stats.dup_bytes as f64 <= self.bucket.allowance + 1.0,
            "I8: {} duplicate bytes > allowance {:.0}",
            self.stats.dup_bytes,
            self.bucket.allowance
        );
        Ok(())
    }

    /// Counters agree with the peer lists and the bitsets.
    fn check_counters(&self) -> Result<(), Violation> {
        for (p, pc) in self.pieces.iter().enumerate() {
            let blocks = self.lay.blocks_of(p, pc.nblocks);
            let nrecv = self.have.count_ones_in(blocks.clone());
            let nreq = self.req.count_ones_in(blocks.clone());
            match pc.st {
                PState::Verified => ensure!(
                    nrecv == pc.nblocks as usize,
                    "piece {p} verified with {nrecv} blocks"
                ),
                _ => ensure!(
                    nrecv == pc.nrecv as usize,
                    "piece {p}: nrecv {} but {nrecv} have bits",
                    pc.nrecv
                ),
            }
            ensure!(
                nreq == pc.nreq as usize,
                "piece {p}: nreq {} but {nreq} req bits",
                pc.nreq
            );
            ensure!(
                self.popen.get(p) == (pc.downloadable() && pc.open() > 0),
                "piece {p}: popen {} but st {:?} open {}",
                self.popen.get(p),
                pc.st,
                pc.open()
            );
            ensure!(
                self.pver.get(p) == (pc.st == PState::Verified),
                "piece {p}: pver mismatch"
            );
            ensure!(
                (pc.aux != NO_AUX) == matches!(pc.st, PState::Partial | PState::Hashing),
                "piece {p}: aux {} st {:?}",
                pc.aux,
                pc.st
            );
            for g in blocks.clone() {
                ensure!(
                    !(self.have.get(g) && self.req.get(g)),
                    "block {g} both received and requested"
                );
            }
            if let Some(aux) = self.aux.get(pc.aux).filter(|_| pc.aux != NO_AUX) {
                for (b, ba) in aux.blocks.iter().enumerate().take(pc.nblocks as usize) {
                    let key = seedpipe_types::BlockKey {
                        piece: seedpipe_types::PieceIdx(p as u32),
                        block: b as u16,
                    };
                    let (mut live, mut open, mut entries) = (0u8, 0u8, 0u8);
                    for pr in self.peers.iter().flatten() {
                        for e in pr
                            .reqs
                            .iter()
                            .filter(|e| e.key == key && e.generation == pc.generation)
                        {
                            entries += 1;
                            if e.state != ReqState::Cancelled {
                                open += 1;
                            }
                            if e.state == ReqState::Live {
                                live += 1;
                            }
                        }
                    }
                    ensure!(
                        (ba.live, ba.open, ba.entries) == (live, open, entries),
                        "block {key}: aux {:?} but lists say live {live} open {open} entries {entries}",
                        ba
                    );
                    let g = blocks.start + b;
                    ensure!(
                        self.req.get(g) == (live > 0 && !self.have.get(g)),
                        "block {key}: req bit {} with {live} live",
                        self.req.get(g)
                    );
                }
            }
        }
        for pr in self.peers.iter().flatten() {
            let live = pr.reqs.iter().filter(|e| e.state == ReqState::Live).count() as u32;
            let bytes: u64 = pr
                .reqs
                .iter()
                .filter(|e| e.state == ReqState::Live)
                .map(|e| e.len as u64)
                .sum();
            let crit = pr
                .reqs
                .iter()
                .filter(|e| e.state == ReqState::Live && e.critical)
                .count() as u32;
            let open = pr
                .reqs
                .iter()
                .filter(|e| e.state != ReqState::Cancelled)
                .count() as u32;
            ensure!(
                (pr.live, pr.live_bytes, pr.crit_live, pr.open_entries)
                    == (live, bytes, crit, open),
                "peer {}: counters ({}, {}, {}, {}) vs list ({live}, {bytes}, {crit}, {open})",
                pr.slot.0,
                pr.live,
                pr.live_bytes,
                pr.crit_live,
                pr.open_entries
            );
        }
        Ok(())
    }

    /// I1: payload within the cap, the extra piece only for Critical (the budget
    /// enforces the split; here the totals).
    fn check_memory(&self) -> Result<(), Violation> {
        let slabs: u64 = self.pieces.iter().map(|p| p.slabs as u64).sum();
        ensure!(
            slabs == self.reserved,
            "reserved {} but pieces hold {slabs}",
            self.reserved
        );
        ensure!(
            self.slab_res.count_ones() as u64 == slabs,
            "slab bits {} vs {slabs}",
            self.slab_res.count_ones()
        );
        let cap = self.cap_bytes / SLAB_LEN as u64;
        let piece = self.lay.piece_len.div_ceil(SLAB_LEN as u64);
        ensure!(
            self.reserved <= cap + piece + self.cap_grace,
            "I1: {} slabs reserved, cap {cap} + one piece {piece}",
            self.reserved
        );
        for (p, pc) in self.pieces.iter().enumerate() {
            if matches!(pc.st, PState::Absent) {
                ensure!(
                    pc.slabs == 0 && pc.nrecv == 0,
                    "absent piece {p} holds memory"
                );
            }
        }
        Ok(())
    }

    /// I2 (only verified pieces are published), I3 (hashing pieces keep their memory),
    /// I6 is checked on every generation bump.
    fn check_pieces(&self) -> Result<(), Violation> {
        for (p, pc) in self.pieces.iter().enumerate() {
            if pc.st == PState::Verified {
                ensure!(
                    pc.published == Some(pc.generation),
                    "I2: piece {p} verified but published {:?}",
                    pc.published
                );
            }
            if pc.st == PState::Hashing {
                ensure!(
                    pc.nrecv == pc.nblocks,
                    "hashing piece {p} with missing blocks"
                );
            }
            if pc.evictable {
                ensure!(
                    pc.st == PState::Verified && !self.protected(p as u32),
                    "I3: piece {p} evictable but protected"
                );
            }
        }
        Ok(())
    }

    /// I5 (depth), I7 (no request for a piece the peer lacks, no block twice to one peer).
    fn check_peers(&self) -> Result<(), Violation> {
        for pr in self.peers.iter().flatten() {
            let hard = pr.hard_max(&self.cfg) + 2 * self.cfg.critical_overshoot_blocks;
            ensure!(
                pr.live <= hard,
                "I5: peer {} has {} live, ceiling {hard}",
                pr.slot.0,
                pr.live
            );
            for (i, e) in pr.reqs.iter().enumerate() {
                let cur = self.pieces[e.key.piece.usize()].generation;
                if e.generation == cur && e.state != ReqState::Cancelled {
                    ensure!(
                        pr.holds(e.key.piece.usize()),
                        "I7: peer {} has request {} for a piece it lacks",
                        pr.slot.0,
                        e.key
                    );
                }
                ensure!(
                    !pr.reqs
                        .iter()
                        .skip(i + 1)
                        .any(|o| o.key == e.key && o.generation == e.generation),
                    "I7: block {} requested twice from peer {}",
                    e.key,
                    pr.slot.0
                );
            }
        }
        Ok(())
    }

    /// I4: a wanted block held by an unchoked peer with free depth is requested in the
    /// same turn, unless a stated rule holds it back (memory full with nothing to
    /// evict, copy limit, unsampled-peer critical cap, slow-peer rule, snubbed peers get
    /// no critical work).
    fn check_liveness(&self, budget: &dyn SlabBudget) -> Result<(), Violation> {
        let now = self.now;
        for (s, pr) in self.peers.iter().enumerate() {
            let Some(pr) = pr else { continue };
            if pr.choked || pr.live >= pr.fill_depth(&self.cfg, now) {
                continue;
            }
            for r in &self.readers {
                let classes: &[usize] = match r.st {
                    RState::Open => &[CRIT, URG, RA],
                    RState::Paused => &[CRIT],
                    RState::Lingering(_) => &[],
                };
                for &k in classes {
                    for p in r.ranges[k].clone() {
                        self.check_piece_live(s, p as usize, budget)?;
                    }
                }
                if r.st == RState::Open {
                    for rg in &r.index {
                        for p in rg.clone() {
                            self.check_piece_live(s, p as usize, budget)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// One piece of I4 for peer `s`. The fill reaches a block by two routes, each
    /// judging a reader its own way, and the block is held back only if every
    /// route that wants it holds it back:
    /// - the critical push, for every active reader with the piece in its critical
    ///   range: no work for a snubbed peer or an unsampled one at its critical cap,
    ///   the slow rule at that reader's slow-rule deadline for the block
    ///   (`Reader::slow_dl_secs`), and memory admission for critical work;
    /// - the class fill, for every open reader with the piece in its urgent,
    ///   readahead or index ranges: the slow rule for the whole piece at that
    ///   reader's slow-rule deadline for the piece start, and memory admission for
    ///   normal work.
    ///
    /// Mixing the two (judging one reader by another's rule) reports a peer the
    /// fill held back on purpose. The copy limit and I7 hold on every route.
    fn check_piece_live(
        &self,
        s: usize,
        p: usize,
        budget: &dyn SlabBudget,
    ) -> Result<(), Violation> {
        let Some(Some(pr)) = self.peers.get(s) else {
            return Ok(());
        };
        let pc = &self.pieces[p];
        if !pc.downloadable() || !pr.holds(p) || self.solo_blocked(s, p) {
            return Ok(());
        }
        let pu = p as u32;
        let crit_readers = || {
            self.readers
                .iter()
                .filter(move |r| r.active() && r.ranges[CRIT].contains(&pu))
        };
        // Critical push: the peer takes critical work at all.
        let crit_route = crit_readers().next().is_some()
            && !pr.snubbed
            && (pr.sampled() || pr.crit_live < self.cfg.unknown_peer_critical);
        // Class fill: some open reader wanting the piece outside its critical range
        // would not skip it for the slow rule.
        let start = self.lay.piece_start(p);
        let class_route = self
            .readers
            .iter()
            .filter(|r| {
                r.st == RState::Open
                    && (r.ranges[URG].contains(&pu)
                        || r.ranges[RA].contains(&pu)
                        || r.index.iter().any(|rg| rg.contains(&pu)))
            })
            .any(|r| !self.slow_skip(s, p, r.slow_dl_secs(start, &self.cfg), true));
        if !crit_route && !class_route {
            return Ok(());
        }
        // A critical piece may also take a last-resort victim (see
        // `last_resort_victim`), so memory holds it back only when none is left.
        // A piece only paused readers want takes free memory only while a player
        // plays (`reserve_slab`), and never the emergency space.
        let paused_only = self.paused_only(p);
        let no_victim = budget.headroom() == 0
            && (if paused_only {
                self.playing()
                    || (self.choose_victim(p, self.now).is_none()
                        && self.lingering_freeable().is_empty())
            } else {
                self.choose_victim(p, self.now).is_none()
                    && !(self.critical_piece(p) && self.last_resort_victim(p).is_some())
            });
        let crit_full = paused_only || self.critical_full_for(p);
        for g in self.lay.blocks_of(p, pc.nblocks) {
            if self.have.get(g) || self.req.get(g) {
                continue;
            }
            let key = self.lay.key(g);
            if let Some(b) = self
                .aux
                .get(pc.aux)
                .filter(|_| pc.aux != NO_AUX)
                .and_then(|a| a.blocks.get(key.block as usize))
            {
                if b.open >= MAX_OPEN {
                    continue;
                }
                if b.entries > 0 && pr.has_entry(key, pc.generation) {
                    continue;
                }
            }
            let unreservable = !self.slab_res.get(self.lay.gslab(key)) && no_victim;
            let by_class = class_route && !unreservable;
            let by_crit = !by_class && crit_route && !(unreservable && crit_full) && {
                let off = self.lay.offset(g);
                crit_readers().any(|r| !self.slow_skip(s, p, r.slow_dl_secs(off, &self.cfg), false))
            };
            if !by_class && !by_crit {
                continue;
            }
            return Err(Violation(format!(
                "I4: block {key} wanted ({} route) and open, peer {} idle with {}/{} on the wire",
                if by_crit { "critical" } else { "class" },
                pr.slot.0,
                pr.live,
                pr.depth(&self.cfg, self.now)
            )));
        }
        Ok(())
    }
}
