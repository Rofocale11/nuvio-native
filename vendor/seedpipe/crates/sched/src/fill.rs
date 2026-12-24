//! Choosing blocks (§8).
//!
//! - **Critical push**: open blocks of every reader's critical range, in deadline
//!   order (pieces readers wait for first, `crit_order`), each to the eligible
//!   holder with the lowest eta = base_lat + (on_wire + 16 KiB) / rate. Unsampled
//!   peers get eta = 2 x median base_lat and at most 4 critical blocks; the push
//!   may exceed depth by 8 blocks.
//! - **Fill**: for one peer with free depth, classes Urgent, Readahead, Index in
//!   strict order; inside a class, readers are merged by deadline (EDF), and each
//!   reader's range is scanned from a frontier cursor with word-wise bit operations
//!   (first block with `!(have | req)` in a piece that is open and the peer holds).
//!   No allocation, cost proportional to blocks emitted plus a few words per range.
//! - **Head rescue** (`dup.rs`): head blocks whose only copy sits on a rel-slow
//!   peer are moved (unsent) or raced (on the wire) to a faster holder.
//! - **Seek sweep**: unwanted requests are retracted (unsent) or cancelled (on the
//!   wire), except blocks of pieces more than half received near some reader.

use seedpipe_types::{Admit, BLOCK_LEN, BlockKey, PeerSlot, PieceIdx, SlabBudget, Tick, ticks};
use smallvec::SmallVec;

use crate::api::Command;
use crate::peer::{ReqState, WireReq};
use crate::piece::{MAX_OPEN, NO_AUX, PState};
use crate::reader::{CRIT, RA, RState, URG};
use crate::{NEVER, Scheduler, violation};

/// Candidate peer for the critical push.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cand {
    slot: u32,
    rate: f64,
    base: Tick,
    sampled: bool,
    cap: u32,
}

/// One reader's stream inside a class merge.
#[derive(Clone, Copy, Debug)]
struct Head {
    g: usize,
    dl: f64,
    reader: u16,
    /// Class range index (0..3) or 3 + index range.
    which: u8,
}

/// Inline capacity of the per-class merge: readers x ranges before spilling.
const HEADS: usize = 16;
/// `fill_class` marker: the Index class's prober ranges only.
const HINTED: u8 = u8::MAX;

impl Scheduler {
    /// Rescue head blocks held by slow peers, push critical blocks, fill dirty
    /// peers, run the duplicate pass.
    pub(crate) fn schedule(
        &mut self,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if self.readers.iter().any(|r| r.active()) {
            // A piece dropped while scheduling (abandoned partial) frees depth on
            // peers already visited; go round again so none stays idle (I4).
            if self.readers.iter().any(|r| r.active() && r.ladder >= 1) {
                self.dup_pass(now, true, budget, out);
            }
            if self.rescue_readers().next().is_some() {
                self.rescue_head(now, budget, out);
            } else {
                // Nobody to rescue for: the duplicate floor is off again.
                self.rescue_pending = false;
            }
            for round in 0..3 {
                let drops = self.drops;
                self.push_critical(now, budget, out);
                if self.dirty_all || round > 0 {
                    for s in 0..self.peers.len() {
                        self.fill_peer(s, now, budget, out);
                    }
                } else {
                    let mut k = 0;
                    while k < self.dirty.len() {
                        let s = self.dirty[k] as usize;
                        self.fill_peer(s, now, budget, out);
                        k += 1;
                    }
                }
                if self.drops == drops {
                    break;
                }
            }
            self.dup_pass(now, false, budget, out);
        }
        for k in 0..self.dirty.len() {
            let s = self.dirty[k] as usize;
            if let Some(Some(p)) = self.peers.get_mut(s) {
                p.dirty = false;
            }
        }
        self.dirty.clear();
        self.dirty_all = false;
    }

    /// Seconds until peer `q` would deliver one more block (its eta snapshot), or
    /// with `whole_piece` all of piece `p` (a piece is only useful once complete, so
    /// a peer that would take a whole piece is judged by its last block). Snapshot
    /// state only, so the fill and the I4 check (which runs after other peers took
    /// blocks) see the same answer. `None` for an unsampled peer.
    pub(crate) fn slow_eta(
        &self,
        q: &crate::peer::Peer,
        p: usize,
        whole_piece: bool,
    ) -> Option<f64> {
        let snap = q.eta_snap?;
        let extra = if whole_piece {
            // The snapshot already counts one block.
            self.pieces[p].nblocks.saturating_sub(1) as u64 * BLOCK_LEN as u64
        } else {
            0
        };
        Some(ticks::as_secs_f64(snap) + extra as f64 / q.snap_rate)
    }

    /// The blocks of piece `p` the class fill's slow rule charges peer `me`
    /// with (`whole_piece`), less the one its snapshot already counts: the
    /// whole piece, or of a large one `slow_share_bytes` (what one fill would
    /// hand the peer, its depth at the snapshot, if that is more). Every
    /// holder fills the earliest open piece, so no peer delivers a large
    /// piece alone, and each later fill judges its next blocks against the
    /// deadline again. Snapshot state only.
    fn slow_blocks(&self, me: &crate::peer::Peer, p: usize, whole_piece: bool) -> u64 {
        if !whole_piece {
            return 0;
        }
        let whole = self.pieces[p].nblocks as u64;
        let share = self.cfg.slow_share_bytes;
        let n = if share > 0 && self.cfg.slow_ratio.is_finite() {
            whole.min((share / BLOCK_LEN as u64).max(me.snap_depth as u64))
        } else {
            whole
        };
        n.saturating_sub(1)
    }

    /// Seconds until peer `q` would deliver `blocks` more blocks after the
    /// one its eta snapshot counts. `None` for an unsampled peer.
    fn blocks_eta(q: &crate::peer::Peer, blocks: u64) -> Option<f64> {
        let snap = q.eta_snap?;
        Some(ticks::as_secs_f64(snap) + (blocks * BLOCK_LEN as u64) as f64 / q.snap_rate)
    }

    /// Bandwidth-relative slowness: `q` was sampled at the last snapshot and its
    /// rate snapshot times `slow_ratio` is below `top_rate` (the second-best
    /// peer's). A uniformly slow swarm has no such peer; with `slow_ratio`
    /// infinite nobody is. Snapshot state only, like `slow_eta`.
    pub(crate) fn rel_slow(&self, q: &crate::peer::Peer) -> bool {
        q.eta_snap.is_some() && q.snap_rate * self.cfg.slow_ratio < self.top_rate
    }

    /// The rate the slow rule assumes of a peer with no rate snapshot yet:
    /// `top_rate` over `unproven_ratio`. `None` while no peer has shown a
    /// rate (a cold start: every peer is equally unknown) or with the rule
    /// off. Snapshot state only.
    pub(crate) fn unproven_rate(&self) -> Option<f64> {
        (self.cfg.unproven_ratio > 0.0 && self.cfg.slow_ratio.is_finite() && self.top_rate > 0.0)
            .then(|| (self.top_rate / self.cfg.unproven_ratio).max(1.0))
    }

    /// Slow-peer rule (deadline-aware): peer `s` does not get piece `p` (a block
    /// of it, or with `whole_piece` its share of the piece, `slow_blocks`)
    /// due in `dl_secs` if it
    /// would miss that deadline while another unchoked, unsnubbed holder would meet
    /// it, or, when nobody can, while another is at least 4x faster (and a second
    /// sooner): then the block waits for that peer's next free slot rather than
    /// going to whichever slow peer is filled first. A rel-slow peer (`rel_slow`)
    /// must also finish with `slow_slack` to spare, else it gives way to a holder
    /// both `slow_ratio` times faster in bandwidth and `slow_ratio` times sooner
    /// that had room at the snapshot and is not window-limited, so equal-rate
    /// peers never skip each other and a supply-limited swarm (every fast peer
    /// busy) keeps using its slow peers. A peer with no rate snapshot yet is
    /// never held back on its probe (fewer than `unknown_peer_critical` live
    /// requests) or while no peer has shown a rate; past the probe it is
    /// judged as a rel-slow peer at `unproven_rate`, with everything it holds
    /// ahead of the piece (`unproven_ratio`). A peer `slow_eta_own` times
    /// slower than `top_rate` is judged by its snapshot plus the bytes it was
    /// given since (other peers, and every holder it is compared with, by
    /// their snapshots only). Snapshots are refreshed every `eta_refresh`; a
    /// peer's own live requests only grow within a turn (any drop marks it
    /// dirty and it is filled again), so the fill and the I4 check, which
    /// read the same state and pass the same deadline
    /// (`Reader::slow_dl_secs`), agree.
    pub(crate) fn slow_skip(&self, s: usize, p: usize, dl_secs: f64, whole_piece: bool) -> bool {
        let Some(Some(me)) = self.peers.get(s) else {
            return false;
        };
        // The same work for every peer it is compared with: its own share.
        let blocks = self.slow_blocks(me, p, whole_piece);
        let unproven = me.eta_snap.is_none();
        // Its probe: the few requests that give it a rate are never held
        // back, or a peer the rule keeps off every piece could never show one.
        if unproven && me.live < self.cfg.unknown_peer_critical {
            return false;
        }
        let my_rate = if unproven {
            let Some(rate) = self.unproven_rate() else {
                return false;
            };
            rate
        } else {
            me.snap_rate
        };
        let mut mine = match Self::blocks_eta(me, blocks) {
            Some(eta) => eta,
            // Its first block as well as the share.
            None => ((blocks + 1) * BLOCK_LEN as u64) as f64 / my_rate,
        };
        let rs = unproven || self.rel_slow(me);
        if unproven {
            // Everything it holds is ahead of the piece.
            mine += me.live_bytes as f64 / my_rate;
        } else if self.cfg.slow_eta_own > 0.0
            && me.snap_rate * self.cfg.slow_eta_own < self.top_rate
        {
            // Work given to this clearly slower peer since the snapshot
            // (earlier in this fill, or since the last refresh) sits ahead of
            // the piece too. It only grows within a turn, so the I4 check
            // agrees. Not for peers about as fast as the best: among equals,
            // each would look worse than the others' stale snapshots and all
            // would hold back.
            mine += me.live_bytes.saturating_sub(me.snap_live) as f64 / me.snap_rate;
        }
        let thr = if rs {
            dl_secs / self.cfg.slow_slack
        } else {
            dl_secs
        };
        if mine <= thr {
            return false;
        }
        let ratio = self.cfg.slow_ratio;
        let faster = |e: f64, q: &crate::peer::Peer| {
            (e <= dl_secs && mine > dl_secs)
                || (e * 4.0 <= mine && mine - e >= 1.0)
                || (rs
                    && !q.snap_capped
                    && q.snap_room
                    && q.snap_rate >= my_rate * ratio
                    && e * ratio <= mine)
        };
        // A peer parole keeps off the piece is no better (DESIGN §7).
        let better = |q: &crate::peer::Peer| {
            !q.choked
                && !q.snubbed
                && q.holds(p)
                && Self::blocks_eta(q, blocks).is_some_and(|e| faster(e, q))
                && !self.solo_blocked(q.slot.0 as usize, p)
        };
        // Usually one of the two fastest peers settles it; scan only otherwise.
        for (_, slot) in self.fast2.iter().flatten() {
            let i = *slot as usize;
            if i != s
                && self
                    .peers
                    .get(i)
                    .and_then(Option::as_ref)
                    .is_some_and(better)
            {
                return true;
            }
        }
        self.peers
            .iter()
            .enumerate()
            .any(|(i, q)| i != s && q.as_ref().is_some_and(better))
    }

    /// Per-block checks shared by every scan: copy limit, I7, admission (parole
    /// is checked once per piece by the callers).
    pub(crate) fn block_ok(&self, s: usize, g: usize, critical: bool) -> bool {
        let key = self.lay.key(g);
        let pc = &self.pieces[key.piece.usize()];
        if pc.aux != NO_AUX
            && let Some(b) = self
                .aux
                .get(pc.aux)
                .and_then(|a| a.blocks.get(key.block as usize))
        {
            if b.open >= MAX_OPEN {
                return false;
            }
            if b.entries > 0
                && self
                    .peers
                    .get(s)
                    .and_then(Option::as_ref)
                    .is_some_and(|p| p.has_entry(key, pc.generation))
            {
                return false;
            }
        }
        let full = self.full_for(key.piece.usize())
            && (!critical || self.critical_full_for(key.piece.usize()));
        !full || self.slab_res.get(self.lay.gslab(key))
    }

    /// Next block for peer `s` in pieces `range` at or after global block `from`.
    fn next_for_peer(
        &self,
        s: usize,
        ri: usize,
        range: std::ops::Range<u32>,
        from: usize,
        slow: bool,
    ) -> Option<usize> {
        let peer = self.peers.get(s)?.as_ref()?;
        let r = &self.readers[ri];
        let bpp = self.lay.bpp;
        let mut g = from;
        loop {
            let pfrom = ((g / bpp) as u32).max(range.start);
            if pfrom >= range.end {
                return None;
            }
            let pw = self.popen.words();
            // Memory full and nothing evictable: only pieces with slabs already
            // reserved can yield a request. Walk those (a few dozen) instead of
            // every open piece in the window, so an empty fill stays cheap.
            let p = if self.normal_full
                && !self.lingering_may_free
                && !(self.behind_may_free && self.critical_in(&range))
            {
                self.partials
                    .iter()
                    .map(|&q| q as usize)
                    .filter(|&q| {
                        q >= pfrom as usize
                            && q < range.end as usize
                            && self.popen.get(q)
                            && (peer.have_all || peer.has.get(q))
                            && self.pieces[q].slabs > 0
                    })
                    .min()?
            } else if peer.have_all {
                self.popen
                    .first_one_in(pfrom as usize..range.end as usize)?
            } else {
                let hw = peer.has.words();
                self.popen
                    .first_in(pfrom as usize..range.end as usize, |wi| {
                        pw[wi] & hw.get(wi).copied().unwrap_or(0)
                    })?
            };
            let pc = &self.pieces[p];
            let blocks = self.lay.blocks_of(p, pc.nblocks);
            let start = if p == pfrom as usize {
                g.max(blocks.start)
            } else {
                blocks.start
            };
            // A short final piece ends before the next piece's block index.
            g = (p + 1) * bpp;
            if pc.slabs == 0 && self.full_for(p) {
                continue;
            }
            if slow
                && self.slow_skip(
                    s,
                    p,
                    r.slow_dl_secs(self.lay.piece_start(p), &self.cfg),
                    true,
                )
            {
                continue;
            }
            // Parole depends on the peer and the piece, not the block: once here.
            if self.solo_blocked(s, p) {
                continue;
            }
            let (hw, rw) = (self.have.words(), self.req.words());
            let mut b = start;
            while let Some(c) = self.have.first_in(b..blocks.end, |wi| !(hw[wi] | rw[wi])) {
                if self.block_ok(s, c, false) {
                    return Some(c);
                }
                b = c + 1;
            }
        }
    }

    fn range_of(&self, ri: usize, which: u8) -> std::ops::Range<u32> {
        let r = &self.readers[ri];
        if which < 3 {
            r.ranges[which as usize].clone()
        } else {
            r.index.get(which as usize - 3).cloned().unwrap_or(0..0)
        }
    }

    /// Advance a reader's cursor past pieces with nothing open (peer-independent).
    fn advance_cursor(&mut self, ri: usize, which: u8) -> u32 {
        let range = self.range_of(ri, which);
        let r = &self.readers[ri];
        let c = if which < 3 {
            r.cursors[which as usize]
        } else {
            r.index_cursors
                .get(which as usize - 3)
                .copied()
                .unwrap_or(range.end)
        };
        let c = c.clamp(range.start, range.end);
        let c = self
            .popen
            .first_one_in(c as usize..range.end as usize)
            .map_or(range.end, |x| x as u32);
        let r = &mut self.readers[ri];
        if which < 3 {
            r.cursors[which as usize] = c;
        } else if let Some(x) = r.index_cursors.get_mut(which as usize - 3) {
            *x = c;
        }
        c
    }

    fn head(&self, s: usize, ri: usize, which: u8, from: usize, slow: bool) -> Option<Head> {
        let range = self.range_of(ri, which);
        let g = self.next_for_peer(s, ri, range, from, slow)?;
        let dl = self.readers[ri].deadline_secs(self.lay.offset(g), &self.cfg);
        Some(Head {
            g,
            dl,
            reader: ri as u16,
            which,
        })
    }

    /// Fill peer `s` up to its depth.
    pub(crate) fn fill_peer(
        &mut self,
        s: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let Some(Some(p)) = self.peers.get(s) else {
            return;
        };
        if p.choked {
            return;
        }
        let depth = p.fill_depth(&self.cfg, now);
        if p.live >= depth {
            return;
        }
        // Only a peer slower than the fastest snapshot can miss a deadline another
        // peer meets, and only a rel-slow one needs the slack; skip the per-piece
        // check otherwise.
        let slow = matches!((p.eta_snap, self.best_eta), (Some(m), Some(b)) if m > b)
            || self.rel_slow(p)
            || (p.eta_snap.is_none() && self.unproven_rate().is_some());
        let mut room = depth - p.live;
        // A prober's index range (MKV Cues, MP4 moov): ExoPlayer reads it right
        // after the head, ffmpeg and mpv only at their first seek. After the
        // critical push it shares the room with the urgent window, half each (an
        // odd slot goes to each in turn, as a block often frees one slot), and
        // takes whatever the urgent window leaves.
        let turn = p.hint_turn;
        if let Some(Some(p)) = self.peers.get_mut(s) {
            p.hint_turn = !turn;
        }
        let half = (room + u32::from(turn)) / 2;
        room = room - half + self.fill_class(s, &[HINTED], half, slow, now, budget, out);
        if room > 0 {
            room = self.fill_class(s, &[URG as u8], room, slow, now, budget, out);
        }
        if room > 0 {
            room = self.fill_class(s, &[HINTED], room, slow, now, budget, out);
        }
        if room > 0 {
            room = self.fill_class(s, &[RA as u8], room, slow, now, budget, out);
        }
        if room > 0 {
            let _ = self.fill_class(s, &[], room, slow, now, budget, out);
        }
    }

    /// EDF merge over every active reader's range of the given class (`classes` empty
    /// = the Index class, [`HINTED`] = its prober ranges).
    #[allow(clippy::too_many_arguments)]
    fn fill_class(
        &mut self,
        s: usize,
        classes: &[u8],
        mut room: u32,
        slow: bool,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) -> u32 {
        let mut heads: SmallVec<[Head; HEADS]> = SmallVec::new();
        for ri in 0..self.readers.len() {
            if self.readers[ri].st != crate::reader::RState::Open {
                continue;
            }
            let n_index = self.readers[ri].index.len();
            let whiches: SmallVec<[u8; 8]> = if classes.is_empty() {
                (0..n_index as u8).map(|i| 3 + i).collect()
            } else if classes == [HINTED] {
                let mask = self.readers[ri].index_hinted;
                (0..n_index as u8)
                    .filter(|i| mask & (1 << i) != 0)
                    .map(|i| 3 + i)
                    .collect()
            } else {
                classes.iter().copied().collect()
            };
            for which in whiches {
                let c = self.advance_cursor(ri, which);
                let from = c as usize * self.lay.bpp;
                if let Some(h) = self.head(s, ri, which, from, slow) {
                    heads.push(h);
                }
            }
        }
        // Piece affinity breaks deadline ties in favour of the piece this peer already
        // works on. Within one reader EDF already finishes pieces in order, so this is
        // all the affinity strict EDF leaves room for.
        let affinity = self
            .peers
            .get(s)
            .and_then(Option::as_ref)
            .and_then(|p| p.affinity);
        while room > 0 {
            let mut best: Option<usize> = None;
            for (k, h) in heads.iter().enumerate() {
                let better = best.is_none_or(|b| {
                    h.dl < heads[b].dl
                        || (h.dl == heads[b].dl && affinity == Some(self.lay.piece_of(h.g) as u32))
                });
                if better {
                    best = Some(k);
                }
            }
            let Some(k) = best else { break };
            let h = heads[k];
            // Another stream may have taken this block (overlapping ranges).
            if self.have.get(h.g) || self.req.get(h.g) {
                match self.head(s, h.reader as usize, h.which, h.g + 1, slow) {
                    Some(n) => heads[k] = n,
                    None => {
                        heads.swap_remove(k);
                    }
                }
                continue;
            }
            if self.emit_request(s, h.g, false, false, now, budget, out) {
                room -= 1;
                if let Some(Some(p)) = self.peers.get_mut(s) {
                    p.affinity = Some(self.lay.piece_of(h.g) as u32);
                }
            }
            match self.head(s, h.reader as usize, h.which, h.g + 1, slow) {
                Some(n) => heads[k] = n,
                None => {
                    heads.swap_remove(k);
                }
            }
        }
        room
    }

    /// First block of a reader's critical range that nobody has requested.
    fn next_open_crit(&self, ri: usize, from: usize) -> Option<usize> {
        let range = self.readers[ri].ranges[CRIT].clone();
        let bpp = self.lay.bpp;
        let mut g = from;
        loop {
            let pfrom = ((g / bpp) as u32).max(range.start);
            if pfrom >= range.end {
                return None;
            }
            let p = self
                .popen
                .first_one_in(pfrom as usize..range.end as usize)?;
            let pc = &self.pieces[p];
            let blocks = self.lay.blocks_of(p, pc.nblocks);
            let start = if p == pfrom as usize {
                g.max(blocks.start)
            } else {
                blocks.start
            };
            g = (p + 1) * bpp;
            // Memory refused this paused reader's piece earlier in the turn.
            let paused_blocked = self.paused_full && self.paused_only(p);
            let (hw, rw) = (self.have.words(), self.req.words());
            let mut b = start;
            while let Some(c) = self.have.first_in(b..blocks.end, |wi| !(hw[wi] | rw[wi])) {
                let key = self.lay.key(c);
                let capped = self
                    .aux
                    .get(pc.aux)
                    .and_then(|a| a.blocks.get(key.block as usize))
                    .is_some_and(|x| x.open >= MAX_OPEN);
                let unreservable = (paused_blocked
                    || (self.full_for(p) && self.critical_full_for(p)))
                    && !self.slab_res.get(self.lay.gslab(key));
                if !capped && !unreservable {
                    return Some(c);
                }
                b = c + 1;
            }
        }
    }

    /// Critical push (seek step 3, and whenever critical blocks are open).
    pub(crate) fn push_critical(
        &mut self,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let mut heads: SmallVec<[Head; HEADS]> = SmallVec::new();
        for ri in 0..self.readers.len() {
            if !self.readers[ri].active() {
                continue;
            }
            let c = self.advance_cursor(ri, CRIT as u8);
            if let Some(g) = self.next_open_crit(ri, c as usize * self.lay.bpp) {
                let dl = self.readers[ri].deadline_secs(self.lay.offset(g), &self.cfg);
                heads.push(Head {
                    g,
                    dl,
                    reader: ri as u16,
                    which: CRIT as u8,
                });
            }
        }
        if heads.is_empty() {
            return;
        }
        let mut cands = std::mem::take(&mut self.scratch_cands);
        cands.clear();
        let ucap = self.cfg.unknown_peer_critical;
        for p in self.peers.iter().flatten() {
            if p.choked || p.snubbed {
                continue;
            }
            // reqq is a soft cap here: the overshoot may pass it only by the
            // requests estimated to be on the wire rather than in the peer's
            // queue (`queue_room`). A hard cap at reqq slowed the sim's seed 40.
            let cap = (p.depth(&self.cfg, now) + self.cfg.critical_overshoot_blocks)
                .min(p.queue_room(now));
            if p.live >= cap || (!p.sampled() && p.crit_live >= ucap) {
                continue;
            }
            cands.push(Cand {
                slot: p.slot.0,
                rate: p.cap_rate(now).max(1.0),
                base: p.base_lat.unwrap_or(0),
                sampled: p.sampled(),
                cap,
            });
        }
        let unknown = 2 * self.median_lat;
        while !cands.is_empty() {
            let mut best: Option<usize> = None;
            for (k, h) in heads.iter().enumerate() {
                if best.is_none_or(|b| self.crit_order(h) < self.crit_order(&heads[b])) {
                    best = Some(k);
                }
            }
            let Some(k) = best else { break };
            let h = heads[k];
            let g = h.g;
            let key = self.lay.key(g);
            let p = key.piece.usize();
            if !self.have.get(g) && !self.req.get(g) {
                let generation = self.pieces[p].generation;
                let sdl =
                    self.readers[h.reader as usize].slow_dl_secs(self.lay.offset(g), &self.cfg);
                let rest = self.whole_piece_rest(p);
                let mut pick: Option<(Tick, usize)> = None;
                for (ci, c) in cands.iter().enumerate() {
                    let Some(Some(pr)) = self.peers.get(c.slot as usize) else {
                        continue;
                    };
                    if !pr.holds(p) || pr.live >= c.cap || (!c.sampled && pr.crit_live >= ucap) {
                        continue;
                    }
                    if pr.has_entry(key, generation)
                        || self.solo_blocked(c.slot as usize, p)
                        || self.slow_skip(c.slot as usize, p, sdl, false)
                    {
                        continue;
                    }
                    let mut eta = if c.sampled {
                        c.base + ((pr.live_bytes + BLOCK_LEN as u64) as f64 / c.rate * 1e6) as Tick
                    } else {
                        // Tie-break unsampled peers by how many critical blocks they hold.
                        unknown + pr.crit_live as Tick
                    };
                    if pick.is_some_and(|(b, _)| eta >= b) {
                        continue;
                    }
                    // The piece is only useful once whole: while a faster peer has
                    // room (`fast_room`), a rel-slow peer not yet working on it is
                    // judged by the rest of it too, so with an empty queue it no
                    // longer ties with a fast peer at depth. With every faster
                    // peer busy the head needs the slow peers' blocks as well.
                    // (Every peer judged so would hand the whole piece to the first
                    // one to take a block of it, and the push would stop spreading.)
                    if c.sampled
                        && rest > 0
                        && self.rel_slow(pr)
                        && self.fast_room
                        && !pr.reqs.iter().any(|e| {
                            e.key.piece == key.piece
                                && e.generation == generation
                                && e.state == ReqState::Live
                        })
                    {
                        eta += (rest as f64 / c.rate * 1e6) as Tick;
                    }
                    if pick.is_none_or(|(b, _)| eta < b) {
                        pick = Some((eta, ci));
                    }
                }
                if let Some((_, ci)) = pick {
                    let slot = cands[ci].slot as usize;
                    self.emit_request(slot, g, true, false, now, budget, out);
                    let full = self
                        .peers
                        .get(slot)
                        .and_then(Option::as_ref)
                        .is_none_or(|pr| {
                            pr.live >= cands[ci].cap || (!cands[ci].sampled && pr.crit_live >= ucap)
                        });
                    if full {
                        cands.swap_remove(ci);
                    }
                }
            }
            let ri = h.reader as usize;
            match self.next_open_crit(ri, g + 1) {
                Some(n) => {
                    let dl = self.readers[ri].deadline_secs(self.lay.offset(n), &self.cfg);
                    heads[k] = Head {
                        g: n,
                        dl,
                        reader: h.reader,
                        which: h.which,
                    };
                }
                None => {
                    heads.swap_remove(k);
                }
            }
            if heads.is_empty() {
                break;
            }
        }
        self.scratch_cands = cands;
    }

    /// Order of the critical push, lowest first: the piece a reader waits for,
    /// the longest wait first, then blocks by deadline. A waiting reader can use
    /// nothing of its piece until all of it is in, so its last blocks are as late
    /// as its first; by offset they would give way to every reader that opens.
    fn crit_order(&self, h: &Head) -> (f64, Tick) {
        match self.readers[h.reader as usize].waiting {
            Some((p, since)) if p.usize() == self.lay.piece_of(h.g) => (f64::MIN, since),
            _ => (h.dl, 0),
        }
    }

    /// Bytes of piece `p` still missing besides one block: what a rel-slow peer
    /// not yet working on `p` adds to its critical-push eta.
    fn whole_piece_rest(&self, p: usize) -> u64 {
        let pc = &self.pieces[p];
        pc.nblocks.saturating_sub(pc.nrecv).saturating_sub(1) as u64 * BLOCK_LEN as u64
    }

    /// Normal reservations are known to fail this turn for piece `p`. An urgent
    /// piece may still succeed by ending lingering readers, a critical one by the
    /// last resort (`last_resort_victim`).
    pub(crate) fn full_for(&self, p: usize) -> bool {
        self.normal_full
            && !(self.lingering_may_free && self.urgent_piece(p))
            && !(self.behind_may_free && self.critical_piece(p))
    }

    /// The emergency slabs are no use to piece `p` this turn. While another piece
    /// owns them, `p` may have what it left over once it has all its own slabs, but
    /// only if that covers everything `p` still lacks (`reserve_slab`).
    pub(crate) fn critical_full_for(&self, p: usize) -> bool {
        self.crit_full
            || self.critical_reservation.is_some_and(|owner| {
                owner != p
                    && (self.missing_slabs(owner) > 0 || self.missing_slabs(p) >= self.crit_short)
            })
    }

    /// Slabs of piece `p` not reserved yet.
    fn missing_slabs(&self, p: usize) -> u32 {
        let all = self.geom.slabs_in(PieceIdx(p as u32));
        all.saturating_sub(self.pieces[p].slabs) as u32
    }

    /// Reserve one slab for piece `p`, evicting as needed. Keep emergency slabs
    /// with one piece so competing partials cannot consume all completion space;
    /// what it leaves over goes to a piece only whole, so then every slab `p` still
    /// lacks is reserved (`take_slabs`).
    fn reserve_slab(
        &mut self,
        p: usize,
        critical: bool,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) -> bool {
        if self.paused_only(p) {
            // Only paused readers want `p`: free memory only while someone plays.
            // Evicting for it would take a player's pieces, and the player would
            // take this one back as a last resort, over and over. With nobody
            // playing, it may evict and end lingering readers like any piece.
            loop {
                if !self.paused_full && budget.try_reserve(1, Admit::Normal).is_ok() {
                    return true;
                }
                if self.paused_full || self.playing() {
                    self.paused_full = true;
                    return false;
                }
                if !self.evict_one(p, now, budget, out) && !self.drop_lingering(now) {
                    self.paused_full = true;
                    return false;
                }
            }
        }
        loop {
            if !self.full_for(p) {
                loop {
                    if budget.try_reserve(1, Admit::Normal).is_ok() {
                        return true;
                    }
                    if !self.evict_one(p, now, budget, out) {
                        // Closed readers that linger must not starve an active one.
                        let urgent = self.urgent_piece(p);
                        if urgent && self.drop_lingering(now) {
                            continue;
                        }
                        // A readahead piece failing must not stop a later urgent piece in
                        // this turn from ending lingering readers that hold the memory,
                        // and no failure here may stop a later critical piece from
                        // taking a last-resort victim.
                        if !urgent && !self.lingering_freeable().is_empty() {
                            self.lingering_may_free = true;
                        }
                        // Cheap: the first critical piece that finds no last-resort
                        // victim clears it.
                        self.behind_may_free = true;
                        self.normal_full = true;
                        break;
                    }
                }
            }
            if critical && !self.critical_full_for(p) {
                // What another piece left over is taken for the whole piece or not at
                // all: two pieces with a part each might both never finish.
                let leftover = self.critical_reservation.is_some_and(|owner| owner != p);
                let n = if leftover { self.missing_slabs(p) } else { 1 };
                if budget.try_reserve(n, Admit::Critical).is_ok() {
                    self.critical_reservation = Some(p);
                    if leftover {
                        self.take_slabs(p);
                    }
                    if self.missing_slabs(p) <= 1 {
                        // `p` has all its slabs now: pieces refused earlier this turn
                        // may fit in the rest, so go round again (`schedule`).
                        self.drops += 1;
                    }
                    return true;
                }
                if leftover {
                    self.crit_short = n;
                } else {
                    self.crit_full = true;
                }
            }
            self.mem_blocked = true;
            if !self.critical_piece(p) {
                return false;
            }
            // Last resort: every resident piece is protected and the emergency slabs
            // are taken, typically by a critical piece that verified and is still
            // protected (kept behind its reader, pinned, in another reader's window).
            // It keeps its slabs while the budget stays full, so without this the
            // reader never moves on.
            match self.last_resort_victim(p) {
                Some(v) => self.evict_last_resort(v, p, now, budget, out),
                None => {
                    if self.last_resort_exhausted(p) {
                        self.behind_may_free = false;
                    }
                    return false;
                }
            }
        }
    }

    /// Mark every slab of piece `p` reserved; the budget has granted them.
    fn take_slabs(&mut self, p: usize) {
        self.reserved += self.missing_slabs(p) as u64;
        let all = self.geom.slabs_in(PieceIdx(p as u32));
        for slab in self.lay.slabs_of(p, all) {
            self.slab_res.set(slab, true);
        }
        self.pieces[p].slabs = all;
    }

    /// Whether `p` is wanted, and only by paused readers.
    pub(crate) fn paused_only(&self, p: usize) -> bool {
        let mut paused = false;
        for r in self.readers.iter().filter(|r| r.wants(p as u32)) {
            if r.st != RState::Paused {
                return false;
            }
            paused = true;
        }
        paused
    }

    /// Whether some reader is open (a player pulls from it).
    pub(crate) fn playing(&self) -> bool {
        self.readers.iter().any(|r| r.st == RState::Open)
    }

    /// Whether some active reader has piece `p` in its critical or urgent range.
    pub(crate) fn urgent_piece(&self, p: usize) -> bool {
        self.readers
            .iter()
            .any(|r| r.active() && r.wants_urgent(p as u32))
    }

    /// Whether some open reader's critical range overlaps `range`.
    fn critical_in(&self, range: &std::ops::Range<u32>) -> bool {
        self.readers.iter().any(|r| {
            let c = &r.ranges[CRIT];
            r.st == RState::Open && c.start < range.end && range.start < c.end
        })
    }

    /// Whether some open reader has piece `p` in its critical range: only these
    /// may take a last-resort victim. A paused reader's window is itself a
    /// last-resort victim (`last_resort_rank`); letting it take one back would
    /// have it and a playing reader evict each other's pieces for as long as it
    /// stays paused.
    pub(crate) fn critical_piece(&self, p: usize) -> bool {
        self.readers
            .iter()
            .any(|r| r.st == RState::Open && r.ranges[CRIT].contains(&(p as u32)))
    }

    /// Emit one Request (after admission). `dup` marks an extra copy of a block that
    /// already has a request.
    // Hot path: the arguments are the per-call state of one fill pass, and bundling
    // them into a struct would only add indirection.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_request(
        &mut self,
        s: usize,
        g: usize,
        critical: bool,
        dup: bool,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) -> bool {
        if !self.peers.get(s).is_some_and(Option::is_some) {
            return false;
        }
        let key = self.lay.key(g);
        let p = key.piece.usize();
        let slab = self.lay.gslab(key);
        if !self.slab_res.get(slab) {
            if !self.reserve_slab(p, critical, now, budget, out) {
                return false;
            }
            // With memory full the class fill offers only blocks of reserved slabs,
            // so this slab's other blocks just became fillable for peers already
            // filled (or not dirty) this turn: offer them again (I4).
            if self.normal_full {
                self.dirty_all = true;
            }
            if !self.slab_res.get(slab) {
                self.slab_res.set(slab, true);
                self.pieces[p].slabs += 1;
                self.reserved += 1;
            }
        }
        if self.pieces[p].st == PState::Absent {
            self.pieces[p].st = PState::Partial;
            self.pieces[p].aux = self.aux.alloc();
            self.pieces[p].last_wanted = now;
            self.partials.push(p as u32);
        }
        self.parole_claim(s, p);
        let urgent = critical || self.urgent_piece(p);
        let len = self.block_len(key);
        let generation = self.pieces[p].generation;
        let median = self.median_lat;
        let cfg = &self.cfg;
        let Some(Some(pr)) = self.peers.get_mut(s) else {
            return false;
        };
        let timeout = pr.timeout(cfg);
        let dup_at = if urgent {
            let eta = pr.eta(now, 0).unwrap_or(2 * median);
            let slack = ((eta as f64 * cfg.dup_late_fraction) as Tick).max(cfg.dup_late_floor);
            now + eta + slack
        } else {
            NEVER
        };
        if pr.live == 0 {
            pr.busy_since = now;
        }
        pr.reqs.push_back(WireReq {
            key,
            generation,
            len,
            sent_at: now,
            queued: pr.live > 0,
            due: now + timeout,
            dup_at,
            state: ReqState::Live,
            on_wire: false,
            critical,
            cancelled_at: 0,
        });
        pr.live += 1;
        pr.live_bytes += len as u64;
        pr.crit_live += critical as u32;
        pr.open_entries += 1;
        pr.rate.start(now);
        pr.sat_note(now, 0, cfg);
        pr.next_due = pr.next_due.min(now + timeout).min(dup_at);
        let depth = pr.depth(cfg, now);
        let holds = pr.holds(p);
        let live = pr.live;
        let peer = pr.slot;
        if live > depth + cfg.critical_overshoot_blocks {
            violation!(
                self,
                "I5: peer {} has {} on the wire, depth {}",
                peer.0,
                live,
                depth
            );
        }
        if !holds {
            violation!(
                self,
                "I7: request {key} to peer {} that lacks the piece",
                peer.0
            );
        }
        if let Some(b) = self
            .aux
            .get_mut(self.pieces[p].aux)
            .and_then(|a| a.blocks.get_mut(key.block as usize))
        {
            b.live = b.live.saturating_add(1);
            b.open = b.open.saturating_add(1);
            b.entries = b.entries.saturating_add(1);
        }
        if !self.have.get(g) && !self.req.get(g) {
            self.req.set(g, true);
            self.pieces[p].nreq += 1;
            self.sync_popen(p);
        }
        self.stats.requests += 1;
        if dup {
            self.stats.duplicates += 1;
            self.stats.dup_bytes += len as u64;
        }
        self.rate_dl.start(now);
        out.push(Command::Request {
            peer,
            key,
            generation,
            critical,
        });
        true
    }

    /// Seek step 2: drop requests no reader wants. Unsent ones are retracted for free,
    /// on-wire ones cancelled, except blocks of pieces more than half received that lie
    /// within 2 x window of some reader (cheap to finish, likely read soon).
    pub(crate) fn sweep_unwanted(&mut self, now: Tick, out: &mut Vec<Command>) {
        let mut changed = false;
        for s in 0..self.peers.len() {
            let mut i = match &self.peers[s] {
                Some(p) => p.reqs.len(),
                None => continue,
            };
            while i > 0 {
                i -= 1;
                let Some(e) = self.peers[s].as_ref().and_then(|p| p.reqs.get(i)).copied() else {
                    continue;
                };
                if e.state == ReqState::Cancelled {
                    continue;
                }
                let p = e.key.piece.usize();
                if self.pieces[p].generation != e.generation || self.wanted(p as u32) {
                    continue;
                }
                if e.on_wire && self.half_done_near_reader(p) {
                    continue;
                }
                self.drop_request(s, i, now, out);
                changed = true;
            }
        }
        if changed {
            // The old queues can make peer snapshots look slow after a seek.
            self.eta_refresh_at = now;
            self.refresh_snapshots(now);
        }
    }

    fn half_done_near_reader(&self, p: usize) -> bool {
        let pc = &self.pieces[p];
        if (pc.nrecv as u32) * 2 <= pc.nblocks as u32 {
            return false;
        }
        let start = self.lay.piece_start(p);
        let end = start + self.lay.piece_len;
        self.readers.iter().filter(|r| r.active()).any(|r| {
            let reach = 2 * r.window;
            end + reach > r.pos && start < r.pos + reach
        })
    }

    /// Key helper for tests and the sim: the block key at a byte offset.
    #[allow(dead_code)]
    pub(crate) fn key_at(&self, off: u64) -> Option<BlockKey> {
        self.geom.block_at(off)
    }

    /// Slot helper.
    #[allow(dead_code)]
    pub(crate) fn slot(s: usize) -> PeerSlot {
        PeerSlot(s as u32)
    }
}
