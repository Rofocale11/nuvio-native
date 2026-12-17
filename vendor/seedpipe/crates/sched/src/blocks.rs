//! Peer events and block arrivals: join/leave, choke, have, reject, sent, block done,
//! plus the shared request bookkeeping (cancel, retract, reopen).

use seedpipe_types::{BLOCK_LEN, BitSet, BlockKey, Gen, PeerSlot, PieceIdx, Tick, ticks};

use crate::api::Command;
use crate::peer::{Peer, ReqState, WireReq};
use crate::piece::{NO_AUX, PState};
use crate::reader::CRIT;
use crate::{NEVER, Scheduler, violation};

impl Scheduler {
    pub(crate) fn on_peer_joined(
        &mut self,
        peer: PeerSlot,
        has: BitSet,
        fast: bool,
        reqq: u16,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let s = peer.0 as usize;
        if self.peers.get(s).is_some_and(Option::is_some) {
            self.remove_peer(s);
        }
        if self.peers.len() <= s {
            self.peers.resize_with(s + 1, || None);
        }
        let n = self.lay.num_pieces;
        let has = if has.len() == n {
            has
        } else {
            let mut b = BitSet::new(n);
            for i in has.iter_ones() {
                b.set(i, true);
            }
            b
        };
        let have_all = has.all();
        let mut p = Peer::new(peer, has, have_all, fast, reqq, now, &self.cfg);
        if self.peer_has_wanted_piece(&p) {
            p.interested = true;
            out.push(Command::Interest { peer, on: true });
        }
        self.peers[s] = Some(p);
        self.mark_dirty(s);
    }

    /// The peer advertised its request queue size, possibly after it joined (a
    /// late BEP 10 handshake): requests already live above the new ceiling are
    /// dropped, newest first, and reopened for the others. Non-critical ones go
    /// down to `hard_max`; critical ones only down to the soft cap the critical
    /// push honours (`queue_room`, within I5's `hard_max + 2 x overshoot`), so the
    /// next fill does not ask again for what was just cancelled.
    pub(crate) fn on_peer_reqq(
        &mut self,
        peer: PeerSlot,
        reqq: u16,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let s = peer.0 as usize;
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        if reqq == 0 {
            return;
        }
        p.reqq = reqq;
        let max = p.hard_max(&self.cfg);
        p.ss_depth = p.ss_depth.min(max);
        // At least the critical push's cap, (depth + overshoot).min(queue_room),
        // as depth <= hard_max + overshoot.
        let soft = p
            .queue_room(now)
            .min(max + 2 * self.cfg.critical_overshoot_blocks);
        for (critical, max) in [(false, max), (true, soft)] {
            loop {
                let Some(Some(p)) = self.peers.get(s) else {
                    return;
                };
                if p.live <= max {
                    break;
                }
                let Some(i) = p
                    .reqs
                    .iter()
                    .rposition(|e| e.state == ReqState::Live && e.critical == critical)
                else {
                    break;
                };
                self.drop_request(s, i, now, out);
            }
        }
        self.mark_dirty(s);
    }

    /// Whether the peer has a piece we have not verified.
    pub(crate) fn peer_has_wanted_piece(&self, p: &Peer) -> bool {
        if p.have_all {
            return self.pver.count_ones() < self.lay.num_pieces;
        }
        p.has
            .words()
            .iter()
            .zip(self.pver.words())
            .any(|(h, v)| h & !v != 0)
    }

    pub(crate) fn on_have(&mut self, peer: PeerSlot, piece: PieceIdx, out: &mut Vec<Command>) {
        let s = peer.0 as usize;
        let verified = self.pver.get(piece.usize());
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        if piece.usize() >= self.lay.num_pieces {
            return;
        }
        p.has.set(piece.usize(), true);
        if !p.interested && !verified {
            p.interested = true;
            out.push(Command::Interest { peer, on: true });
        }
        self.mark_dirty(s);
    }

    pub(crate) fn on_have_all(&mut self, peer: PeerSlot, out: &mut Vec<Command>) {
        let s = peer.0 as usize;
        let all_verified = self.pver.count_ones() == self.lay.num_pieces;
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        p.have_all = true;
        if !p.interested && !all_verified {
            p.interested = true;
            out.push(Command::Interest { peer, on: true });
        }
        self.mark_dirty(s);
    }

    pub(crate) fn on_choked(&mut self, peer: PeerSlot, now: Tick) {
        let s = peer.0 as usize;
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        let newly = !p.choked;
        if newly {
            p.choked = true;
            p.choked_since = now;
        }
        let fast = p.fast;
        // A parole owner that chokes us gives its generation up (§7).
        if newly {
            self.give_up_all(s);
        }
        // A non-Fast peer drops every pending request on choke (BEP 3); a Fast peer
        // keeps them until it rejects or serves them.
        if !fast {
            let mut p = self.peers[s].take();
            if let Some(pr) = p.as_mut() {
                while let Some(e) = pr.remove_at(0) {
                    self.aux_dec(
                        &e,
                        e.state == ReqState::Live,
                        e.state != ReqState::Cancelled,
                        true,
                    );
                }
                pr.recompute_due(&self.cfg);
            }
            self.peers[s] = p;
        }
        // Slow-peer flags of other peers depend on who is unchoked.
        self.dirty_all = true;
    }

    pub(crate) fn on_unchoked(&mut self, peer: PeerSlot, now: Tick) {
        let s = peer.0 as usize;
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        if p.choked {
            p.choked = false;
            p.unchoked_since = now;
        }
        self.mark_dirty(s);
    }

    pub(crate) fn on_rejected(&mut self, peer: PeerSlot, key: BlockKey, refused: bool) {
        let s = peer.0 as usize;
        let cur = match self.pieces.get(key.piece.usize()) {
            Some(pc) => pc.generation,
            None => return,
        };
        let Some(Some(p)) = self.peers.get_mut(s) else {
            return;
        };
        // A reject names only the block, and a peer answers in order, so it is for
        // the oldest entry: with the fast extension, often a request we cancelled
        // when the piece was reset. Matching the current request instead would drop
        // the live one, reopen the block and ask this peer for it a second time.
        // Only the peer's own refusal counts against it, and not the rejects a
        // Fast peer sends for what was pending when it chokes us (BEP 6).
        let refused = refused && !p.choked;
        if let Some(i) = p.forgotten.iter().position(|k| *k == key) {
            // The answer to a request we already stopped tracking.
            p.forgotten.remove(i);
        } else if let Some(e) = p.find(key, None).and_then(|i| p.remove_at(i)) {
            p.recompute_due(&self.cfg);
            self.aux_dec(
                &e,
                e.state == ReqState::Live,
                e.state != ReqState::Cancelled,
                true,
            );
            // A parole owner that refuses a block of its generation gives the
            // generation up at once, rather than at its snub (DESIGN §7).
            if refused && e.generation == cur {
                self.give_up(key.piece.usize(), peer, None);
            }
        }
        self.mark_dirty(s);
    }

    pub(crate) fn on_sent(&mut self, peer: PeerSlot, key: BlockKey) {
        if let Some(Some(p)) = self.peers.get_mut(peer.0 as usize) {
            let _ = p.find(key, None);
        }
    }

    /// Forget a peer, retaining evidence that it supplied data to unfinished pieces.
    pub(crate) fn remove_peer(&mut self, s: usize) {
        let Some(mut pr) = self.peers.get_mut(s).and_then(Option::take) else {
            return;
        };
        while let Some(e) = pr.remove_at(0) {
            self.aux_dec(
                &e,
                e.state == ReqState::Live,
                e.state != ReqState::Cancelled,
                true,
            );
        }
        let slot = pr.slot;
        for i in 0..self.partials.len() {
            let a = self.pieces[self.partials[i] as usize].aux;
            if let Some(aux) = self.aux.get_mut(a)
                && let Some(index) = aux.contrib.iter().position(|&c| c == slot)
            {
                aux.contrib.remove(index);
                aux.departed_contributor = true;
            }
        }
        // A departed parole owner gives its generation up; its slot keeps its
        // place in the turn order (`Piece::passed`).
        self.give_up_all(s);
        self.parole_left(s, pr.origin, &pr.parole_lost);
        self.dirty_all = true;
    }

    /// Decrement the per-block counters for a request of piece generation `e.generation`
    /// that stops being live / open / an entry. Reopens the block when its last live
    /// request goes away.
    pub(crate) fn aux_dec(&mut self, e: &WireReq, live: bool, open: bool, entry: bool) {
        let p = e.key.piece.usize();
        let Some(pc) = self.pieces.get(p) else { return };
        if pc.generation != e.generation || pc.aux == NO_AUX {
            return;
        }
        let Some(aux) = self.aux.get_mut(pc.aux) else {
            return;
        };
        let Some(b) = aux.blocks.get_mut(e.key.block as usize) else {
            return;
        };
        if live {
            b.live = b.live.saturating_sub(1);
        }
        if open {
            b.open = b.open.saturating_sub(1);
        }
        if entry {
            b.entries = b.entries.saturating_sub(1);
        }
        if live && b.live == 0 {
            let g = self.lay.gblock(e.key);
            self.unreq(g);
        }
    }

    /// The block has no live request any more.
    pub(crate) fn unreq(&mut self, g: usize) {
        if !self.req.get(g) {
            return;
        }
        self.req.set(g, false);
        let p = self.lay.piece_of(g);
        let pc = &mut self.pieces[p];
        pc.nreq = pc.nreq.saturating_sub(1);
        if !self.have.get(g) && pc.downloadable() {
            self.popen.set(p, true);
            self.rewind(p as u32);
            // Some other peer may now take it in this same turn (I4).
            self.dirty_all = true;
        }
    }

    pub(crate) fn sync_popen(&mut self, p: usize) {
        let pc = &self.pieces[p];
        self.popen.set(p, pc.downloadable() && pc.open() > 0);
    }

    /// Drop request `i` of peer `s`: Retract if it never left the outbox (free), else
    /// Cancel (the entry stays, marked cancelled, until it expires or arrives).
    pub(crate) fn drop_request(&mut self, s: usize, i: usize, now: Tick, out: &mut Vec<Command>) {
        let cfg = &self.cfg;
        let Some(Some(pr)) = self.peers.get_mut(s) else {
            return;
        };
        let Some(&e) = pr.reqs.get(i) else { return };
        if e.state == ReqState::Cancelled {
            return;
        }
        let peer = pr.slot;
        if !e.on_wire {
            pr.remove_at(i);
            self.stats.retracts += 1;
            out.push(Command::Retract { peer, key: e.key });
            self.aux_dec(&e, e.state == ReqState::Live, true, true);
        } else {
            let expire = now + pr.timeout(cfg);
            pr.mark_cancelled(i, expire, now);
            pr.next_due = pr.next_due.min(expire);
            self.stats.cancels += 1;
            out.push(Command::Cancel { peer, key: e.key });
            self.aux_dec(&e, e.state == ReqState::Live, true, false);
        }
        // Its depth has room again.
        self.mark_dirty(s);
    }

    /// The block arrived from `except`: drop every other copy still open.
    pub(crate) fn cancel_others(
        &mut self,
        key: BlockKey,
        generation: Gen,
        except: usize,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        for s in 0..self.peers.len() {
            if s == except {
                continue;
            }
            let i = match &self.peers[s] {
                Some(p) => p.reqs.iter().position(|e| {
                    e.key == key && e.generation == generation && e.state != ReqState::Cancelled
                }),
                None => None,
            };
            if let Some(i) = i {
                self.drop_request(s, i, now, out);
            }
        }
    }

    pub(crate) fn on_block(
        &mut self,
        peer: PeerSlot,
        key: BlockKey,
        generation: Gen,
        dup: bool,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let p = key.piece.usize();
        let Some(pc) = self.pieces.get(p) else { return };
        if key.block >= pc.nblocks {
            return;
        }
        let g = self.lay.gblock(key);
        let len = self.geom.block_size(key) as u64;
        let s = peer.0 as usize;

        // Peer side: the request is answered, whatever happens to the data.
        let mut entry: Option<WireReq> = None;
        let mut unsnubbed = false;
        if let Some(Some(pr)) = self.peers.get_mut(s) {
            if let Some(i) = pr.find(key, Some(generation)) {
                entry = pr.remove_at(i);
            }
            pr.sat_note(now, len, &self.cfg);
            pr.rate.add(now, len);
            pr.note_bw(now);
            pr.blocks_recv += 1;
            pr.last_block_at = now;
            pr.timeouts_no_data = 0;
            if pr.snubbed {
                pr.snubbed = false;
                // A peer whose rate is known goes back to its BDP depth; restarting
                // slow start at depth_start_blocks would hand a 8 KB/s peer twice
                // the depth its rate supports, every time it recovers from a snub.
                if !pr.sampled() {
                    pr.slow_start = true;
                    pr.ss_depth = self.cfg.depth_start_blocks.max(1);
                    pr.ss_epoch_start = now;
                    pr.ss_epoch_rate = 0.0;
                    pr.ss_epoch_blocks = pr.blocks_recv;
                    pr.ss_epoch_live = pr.live;
                    pr.ss_epoch_depth = pr.ss_depth;
                    pr.ss_undrained = false;
                }
                unsnubbed = true;
            }
            if let Some(e) = &entry {
                pr.sample_latency(now, e);
                if e.state == ReqState::Cancelled {
                    self.stats.cancelled_arrived += 1;
                    // A block that was already in flight when the Cancel went out
                    // arrives within about one round trip: that is not ignoring it.
                    let in_flight = pr
                        .base_lat
                        .or(pr.rtt)
                        .unwrap_or(self.cfg.initial_rtt)
                        .saturating_add(ticks::ms(20));
                    if now.saturating_sub(e.cancelled_at) > in_flight {
                        pr.cancelled_arrived += 1;
                    }
                }
            }
            pr.slow_start_step(&self.cfg, now);
            if pr.reqs.is_empty() {
                pr.recompute_due(&self.cfg);
            }
        }
        if unsnubbed {
            self.dirty_all = true;
        }
        self.mark_dirty(s);

        let pc = &self.pieces[p];
        let slab_ok = self.slab_res.get(self.lay.gslab(key));
        let accept = generation == pc.generation
            && pc.st == PState::Partial
            && !self.have.get(g)
            && !dup
            && slab_ok;
        if accept {
            // On parole only owners are asked for the generation (§7), and the
            // engine takes no block it did not ask that peer for.
            if pc.solo()
                && !self
                    .aux
                    .get(pc.aux)
                    .is_some_and(|a| a.owners.iter().any(|o| o.peer == peer))
            {
                violation!(
                    self,
                    "parole: block {key:?} of generation {generation:?} from {peer:?}, not an owner"
                );
            }
            self.have.set(g, true);
            let pc = &mut self.pieces[p];
            if self.req.get(g) {
                self.req.set(g, false);
                pc.nreq = pc.nreq.saturating_sub(1);
            }
            pc.nrecv += 1;
            if pc.nrecv == pc.nblocks {
                pc.st = PState::Hashing;
            }
            if let Some(aux) = self.aux.get_mut(pc.aux) {
                if self.peers.get(s).is_some_and(Option::is_some) {
                    if !aux.contrib.contains(&peer) {
                        aux.contrib.push(peer);
                    }
                } else {
                    aux.departed_contributor = true;
                }
            }
            self.stats.blocks_received += 1;
            self.stats.bytes_received += len;
            self.rate_dl.add(now, len);
            // Progress for the watchdog of a reader waiting on this piece, or with
            // it in its critical range.
            let pi = key.piece.0;
            for r in &mut self.readers {
                if r.waiting
                    .is_some_and(|(w, _)| w.0 == pi || r.ranges[CRIT].contains(&pi))
                {
                    r.progress = now;
                }
            }
        } else if generation == pc.generation {
            self.stats.dup_blocks_received += 1;
        }
        if let Some(e) = entry {
            self.aux_dec(
                &e,
                e.state == ReqState::Live,
                e.state != ReqState::Cancelled,
                true,
            );
        }
        if accept {
            let other_open = {
                let pc = &self.pieces[p];
                self.aux
                    .get(pc.aux)
                    .and_then(|a| a.blocks.get(key.block as usize))
                    .is_some_and(|b| b.open > 0)
            };
            if other_open {
                self.cancel_others(key, generation, s, now, out);
            }
            self.sync_popen(p);
            self.maybe_hash(p, out);
        }
    }

    /// Bytes of a block.
    pub(crate) fn block_len(&self, key: BlockKey) -> u32 {
        let n = self.geom.block_size(key);
        if n == 0 { BLOCK_LEN } else { n }
    }

    /// Earliest timer of any peer (lower bound).
    pub(crate) fn peers_next_due(&self) -> Tick {
        self.peers
            .iter()
            .flatten()
            .map(|p| p.next_due)
            .min()
            .unwrap_or(NEVER)
    }
}
