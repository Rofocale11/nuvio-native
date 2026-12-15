//! Parole (DESIGN §7): a piece whose generations kept failing with blocks from
//! several peers is fetched from one peer at a time, so a failure names the
//! peer that sent the bad data.
//!
//! Attribution must not depend on anything a peer controls (which block it
//! sends last, when a late block lands, whether it refuses before or after
//! another peer's block). So the scheduler names each owner of the
//! generation, only owners are asked for it, and:
//! - an owner that stops (a request timed out, a refusal, a choke, a snub, a
//!   departure) hands the rest of the generation to the next owner; it is at
//!   fault and goes to the back of the turn order (`Piece::passed`);
//! - a holder much faster than the owner takes the piece over: the generation
//!   is restarted for it alone, so whatever it fetches is its own. If the
//!   taker stops, the generation restarts again rather than passing on with
//!   its blocks; a slot whose peers took over and lost the generation twice
//!   takes over no more (`Piece::outpaced`), whoever is in it. Once a peer
//!   disconnects, its own losses go to its origin, which also counts a
//!   disconnect while it owns a generation it took over and a generation it
//!   took over that failed; no peer whose origin lost twice takes over
//!   (`Scheduler::parole_lost`);
//! - when a generation with one sender fails, that sender is struck; when one
//!   with several owners fails, the owners that stopped are blamed and go to
//!   the back of the turn order. Several owners only come from a stop, so the
//!   peer that stopped is the one that let another in.
//!
//! The generation after a failure goes to a peer that was not blamed, and a
//! peer that takes over answers for the whole generation by itself.

use std::net::SocketAddr;

use seedpipe_types::{BLOCK_LEN, Gen, PeerSlot, PieceIdx, SlabBudget, Tick, ticks};
use smallvec::SmallVec;

use crate::Scheduler;
use crate::api::Command;
use crate::peer::{Peer, ReqState};
use crate::piece::{PState, TAKEOVER_LOSSES};

/// An owner that stopped or is taken over: hand its generation on, or restart
/// it for the taker, at the end of the turn.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GiveUp {
    pub piece: u32,
    pub generation: Gen,
    pub owner: PeerSlot,
    /// The peer that takes the piece over, for speed (the generation restarts
    /// for it); `None` when the owner stopped on its own (it is then at fault).
    pub heir: Option<PeerSlot>,
}

/// One owner of a parole generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub peer: PeerSlot,
    /// The peer's origin (`Peer::origin`), kept for when it has left.
    pub origin: SocketAddr,
    /// It took the piece over from a slower owner (it owns the generation
    /// from the start).
    pub took_over: bool,
    /// It stopped before the end on its own.
    pub at_fault: bool,
}

/// Takeovers of a parole piece lost by one origin (`Scheduler::parole_lost`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Loss {
    pub piece: u32,
    pub origin: SocketAddr,
    pub n: u8,
}

impl Scheduler {
    /// The owner of parole piece `p`'s current generation, if it has one.
    pub(crate) fn parole_owner(&self, p: usize) -> Option<PeerSlot> {
        let pc = &self.pieces[p];
        if !pc.solo() {
            return None;
        }
        self.aux.get(pc.aux).and_then(|a| a.owner)
    }

    /// Parole: whether peer `s` must leave piece `p` to another peer.
    ///
    /// Once the generation has an owner, everyone else is blocked; a peer
    /// that took the piece over (`Piece::heir`) is next while it can fetch. Otherwise
    /// the generation waits for the holder with the earliest turn
    /// (`parole_turn`) that is neither choked nor snubbed, and among those for
    /// the one that would deliver the whole piece soonest: `s` gives way to one
    /// whose whole-piece eta (snapshot, as in the slow rule) is under 2/3 of
    /// its own, or to any sampled one if `s` is unsampled. A peer that is
    /// choked or snubbed, or that cannot be asked any block still missing
    /// (`parole_stuck`), gives way to any holder that is none of these.
    pub(crate) fn solo_blocked(&self, s: usize, p: usize) -> bool {
        let pc = &self.pieces[p];
        if !pc.solo() {
            return false;
        }
        let able = |q: &Peer| !q.choked && !q.snubbed && q.holds(p) && !self.parole_stuck(q, p);
        if let Some(o) = self.aux.get(pc.aux).and_then(|a| a.owner) {
            return o.0 as usize != s;
        }
        if let Some(h) = pc.heir
            && self
                .peers
                .get(h.0 as usize)
                .and_then(Option::as_ref)
                .is_some_and(|q| q.slot == h && able(q))
        {
            return h.0 as usize != s;
        }
        let Some(me) = self.peers.get(s).and_then(Option::as_ref) else {
            return true;
        };
        let mut others = self
            .peers
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != s)
            .filter_map(|(_, q)| q.as_ref())
            .filter(|q| able(q));
        if !able(me) {
            return others.next().is_some();
        }
        let turn = self.parole_turn(me, p);
        let my_eta = self.slow_eta(me, p, true);
        others.any(|q| {
            let t = self.parole_turn(q, p);
            t < turn
                || (t == turn
                    && self
                        .slow_eta(q, p, true)
                        .is_some_and(|e| my_eta.is_none_or(|m| e * 1.5 < m)))
        })
    }

    /// Peer `q`'s place in piece `p`'s turn order, lowest first: a peer that
    /// has not had a turn, then the order of `Piece::passed`. A peer that
    /// connected after the first turn ended (`Piece::turns_since`) comes after
    /// every peer that was there, so reconnecting buys no fresh turn.
    fn parole_turn(&self, q: &Peer, p: usize) -> (bool, usize) {
        let pc = &self.pieces[p];
        let place = pc
            .passed
            .iter()
            .position(|x| *x == q.slot)
            .map_or(0, |i| i + 1);
        (self.parole_newcomer(q, p), place)
    }

    /// Peer `q` has an open entry (a request that timed out and has yet to
    /// expire) for every block of parole piece `p` still missing, so it cannot
    /// be asked for any of them (I7) and must not hold the generation back.
    fn parole_stuck(&self, q: &Peer, p: usize) -> bool {
        let pc = &self.pieces[p];
        let missing = pc.nblocks.saturating_sub(pc.nrecv) as usize;
        let open = q
            .reqs
            .iter()
            .filter(|e| {
                e.key.piece.usize() == p
                    && e.generation == pc.generation
                    && e.state != ReqState::Cancelled
                    && !self.have.get(self.lay.gblock(e.key))
            })
            .count();
        missing > 0 && open >= missing
    }

    /// Peer `q` connected after piece `p`'s first parole turn ended.
    fn parole_newcomer(&self, q: &Peer, p: usize) -> bool {
        let since = self.pieces[p].turns_since;
        since != 0 && q.joined_at > since
    }

    /// A request of a parole generation that has no owner names its owner.
    pub(crate) fn parole_claim(&mut self, s: usize, p: usize) {
        let pc = &mut self.pieces[p];
        if !pc.solo() {
            return;
        }
        let peer = PeerSlot(s as u32);
        let origin = self
            .peers
            .get(s)
            .and_then(Option::as_ref)
            .map_or(SocketAddr::from(([0, 0, 0, 0], 0)), |q| q.origin);
        if let Some(a) = self.aux.get_mut(pc.aux)
            && a.owner.is_none()
        {
            let took_over = pc.heir == Some(peer);
            pc.heir = None;
            a.owner = Some(peer);
            match a.owners.iter_mut().find(|o| o.peer == peer) {
                Some(o) => o.took_over |= took_over,
                None => a.owners.push(Owner {
                    peer,
                    origin,
                    took_over,
                    at_fault: false,
                }),
            }
        }
    }

    /// Parole piece `p`'s generation failed its hash; `sole` is its only sender.
    /// A sole sender is blamed; with several owners, those that stopped on
    /// their own are (see the module doc). Each blamed peer goes to the back of
    /// the turn order, in owner order.
    pub(crate) fn parole_failed(&mut self, p: usize, sole: Option<PeerSlot>) {
        if !self.pieces[p].solo() {
            return;
        }
        self.pieces[p].heir = None;
        // A generation taken over is the taker's from the start, so its failure
        // is a takeover lost, by the ownership record: also when the taker left
        // before the verdict (no longer a sole sender then) and its give-up was
        // skipped while the piece hashed.
        let takers: SmallVec<[(PeerSlot, SocketAddr); 1]> = self
            .aux
            .get(self.pieces[p].aux)
            .map(|a| {
                a.owners
                    .iter()
                    .filter(|o| o.took_over)
                    .map(|o| (o.peer, o.origin))
                    .collect()
            })
            .unwrap_or_default();
        for (slot, origin) in takers {
            self.parole_slot_loss(p, slot);
            self.parole_loss(p, origin, 1);
        }
        let mut blamed: SmallVec<[PeerSlot; 2]> = SmallVec::new();
        if let Some(s) = sole {
            blamed.push(s);
        } else if let Some(a) = self.aux.get(self.pieces[p].aux) {
            blamed.extend(a.owners.iter().filter(|o| o.at_fault).map(|o| o.peer));
            // Several senders but no stop: only a departed sender can do that,
            // and its slot names nobody now. Every owner goes back.
            if blamed.is_empty() {
                blamed.extend(a.owners.iter().map(|o| o.peer));
            }
        }
        for b in blamed {
            self.pass_turn(p, b);
        }
    }

    /// Owner `peer` of parole piece `p` stopped (`heir` None) or is taken over
    /// by `heir`: queue the hand-over for the end of the turn (`run_give_ups`).
    pub(crate) fn give_up(&mut self, p: usize, peer: PeerSlot, heir: Option<PeerSlot>) {
        if self.parole_owner(p) != Some(peer) {
            return;
        }
        let generation = self.pieces[p].generation;
        self.give_ups.push(GiveUp {
            piece: p as u32,
            generation,
            owner: peer,
            heir,
        });
    }

    /// Peer `s` stopped serving us (choke, snub, departure): every parole
    /// generation it owns is given up.
    pub(crate) fn give_up_all(&mut self, s: usize) {
        let peer = PeerSlot(s as u32);
        for i in 0..self.partials.len() {
            let p = self.partials[i] as usize;
            self.give_up(p, peer, None);
        }
    }

    /// Peer `s`, from `origin`, left, having lost the takeovers `lost` while
    /// connected (`Peer::parole_lost`): they go to its origin
    /// (`Scheduler::parole_lost`), so that reconnecting, in any slot, buys
    /// none back. The slot keeps its own count (`Piece::outpaced`), so a peer
    /// that reconnects into it, from any address, buys none back either. A
    /// takeover a peer reusing the slot must not inherit is dropped
    /// (`Piece::heir`). Its place in the turn order stays (`Piece::passed`): a
    /// peer in the slot is a newcomer there anyway.
    pub(crate) fn parole_left(&mut self, s: usize, origin: SocketAddr, lost: &[(u32, u8)]) {
        let slot = PeerSlot(s as u32);
        for pc in self.pieces.iter_mut().filter(|pc| pc.solo()) {
            if pc.heir == Some(slot) {
                pc.heir = None;
            }
        }
        for &(p, n) in lost {
            if self.pieces[p as usize].solo() {
                self.parole_loss(p as usize, origin, n);
            }
        }
    }

    /// Move `peer` to the back of piece `p`'s turn order.
    pub(crate) fn pass_turn(&mut self, p: usize, peer: PeerSlot) {
        let now = self.now;
        let pc = &mut self.pieces[p];
        if pc.passed.is_empty() && pc.turns_since == 0 {
            pc.turns_since = now.max(1);
        }
        pc.passed.retain(|x| *x != peer);
        pc.passed.push(peer);
    }

    /// Hand on the generations whose owners stopped this turn: the old owner's
    /// live requests of the generation are cancelled so the next owner can
    /// take those blocks; a block it still sends is kept (it was asked). When
    /// the eta snapshots were refreshed, a much faster holder takes a piece
    /// over (`parole_taker`): the generation restarts and the taker is next.
    pub(crate) fn run_give_ups(
        &mut self,
        now: Tick,
        slow_check: bool,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if slow_check {
            let mut slow: SmallVec<[(usize, PeerSlot, PeerSlot); 2]> = SmallVec::new();
            for &p in &self.partials {
                let p = p as usize;
                if let Some(o) = self.parole_owner(p)
                    && let Some(t) = self.parole_taker(o, p)
                {
                    slow.push((p, o, t));
                }
            }
            for (p, o, t) in slow {
                self.give_up(p, o, Some(t));
            }
        }
        if self.give_ups.is_empty() {
            return;
        }
        let queue = std::mem::take(&mut self.give_ups);
        for g in &queue {
            let p = g.piece as usize;
            let pc = &self.pieces[p];
            // Already reset, hashing (every block is in: the hash decides), or
            // owned by someone else by now.
            if pc.generation != g.generation
                || pc.st != PState::Partial
                || self.parole_owner(p) != Some(g.owner)
            {
                continue;
            }
            self.stats.parole_given_up += 1;
            if g.heir.is_none() {
                self.pass_turn(p, g.owner);
            }
            // A generation taken over stays the taker's alone: if the taker
            // stops, it restarts rather than passing on with its blocks.
            let taker = self
                .aux
                .get(self.pieces[p].aux)
                .and_then(|a| a.owners.iter().find(|x| x.peer == g.owner))
                .is_some_and(|x| x.took_over);
            if g.heir.is_some() || taker {
                self.parole_restart(p, g.owner, g.heir, now, budget, out);
                continue;
            }
            if let Some(a) = self.aux.get_mut(self.pieces[p].aux) {
                a.owner = None;
                if let Some(o) = a.owners.iter_mut().find(|o| o.peer == g.owner) {
                    o.at_fault = true;
                }
            }
            let s = g.owner.0 as usize;
            let mut i = self
                .peers
                .get(s)
                .and_then(Option::as_ref)
                .map_or(0, |pr| pr.reqs.len());
            while i > 0 {
                i -= 1;
                let hit = self.peers[s]
                    .as_ref()
                    .and_then(|pr| pr.reqs.get(i))
                    .is_some_and(|e| {
                        e.key.piece.usize() == p
                            && e.generation == g.generation
                            && e.state == ReqState::Live
                    });
                if hit {
                    self.drop_request(s, i, now, out);
                }
            }
            self.dirty_all = true;
        }
        let mut queue = queue;
        queue.clear();
        if self.give_ups.is_empty() {
            self.give_ups = queue;
        }
    }

    /// Restart parole piece `p`'s generation: its blocks are dropped, as on an
    /// abandon, with no strike. `heir` takes the piece over from owner `o` and
    /// owns the new generation, so it answers for every block; with no heir, a
    /// taker `o` stopped and the next owner goes by turn. An `o` that had taken
    /// the piece over lost it (`Piece::outpaced`).
    fn parole_restart(
        &mut self,
        p: usize,
        o: PeerSlot,
        heir: Option<PeerSlot>,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let lost = self
            .aux
            .get(self.pieces[p].aux)
            .and_then(|a| a.owners.iter().find(|x| x.peer == o))
            .filter(|x| x.took_over)
            .map(|x| x.origin);
        self.drop_piece(p, now, budget, out);
        self.stats.resets += 1;
        out.push(Command::Reset {
            piece: PieceIdx(p as u32),
            new_generation: self.pieces[p].generation,
            strike: SmallVec::new(),
        });
        // A taker lost the piece by its slot, whoever is in it next. Its origin
        // counts the loss too: when it leaves if it is still here
        // (`Peer::parole_lost`), as its rechokes must bar no one else behind
        // its IP while it stays; at once if it left (by disconnecting).
        self.pieces[p].heir = heir;
        if let Some(origin) = lost {
            self.parole_slot_loss(p, o);
            match self.peers.get_mut(o.0 as usize).and_then(Option::as_mut) {
                Some(q) => match q.parole_lost.iter_mut().find(|x| x.0 as usize == p) {
                    Some(x) => x.1 = x.1.saturating_add(1),
                    None => q.parole_lost.push((p as u32, 1)),
                },
                None => self.parole_loss(p, origin, 1),
            }
        }
        self.dirty_all = true;
    }

    /// The holder that takes parole piece `p` over from owner `o`: the fastest
    /// one, neither choked nor snubbed, that would deliver the whole piece (the
    /// generation restarts for it) at least 4x sooner and a second earlier than
    /// the owner the rest (the slow rule's bar), whatever its turn. A peer
    /// that lost [`TAKEOVER_LOSSES`] generations it took over
    /// (`Piece::outpaced`) does not take over, nor does a peer whose origin
    /// lost that many (`parole_barred`: by disconnecting, or with a generation
    /// that failed), so reconnecting buys no fresh takeovers. The owner is
    /// judged by the blocks it has yet to be asked for, as its queue is
    /// already in its eta snapshot.
    fn parole_taker(&self, o: PeerSlot, p: usize) -> Option<PeerSlot> {
        let owner = self.peers.get(o.0 as usize).and_then(Option::as_ref)?;
        let pc = &self.pieces[p];
        let left = pc.nblocks.saturating_sub(pc.nrecv) as u64;
        let whole = pc.nblocks as u64;
        let generation = pc.generation;
        let queued = owner
            .reqs
            .iter()
            .filter(|e| {
                e.key.piece.usize() == p && e.generation == generation && e.state == ReqState::Live
            })
            .count() as u64;
        // Seconds to deliver `n` more blocks after the snapshot's own block.
        let eta = |q: &Peer, n: u64| -> Option<f64> {
            let snap = q.eta_snap?;
            Some(
                ticks::as_secs_f64(snap)
                    + n.saturating_sub(1) as f64 * BLOCK_LEN as f64 / q.snap_rate,
            )
        };
        let mine = eta(owner, left.saturating_sub(queued).max(1))?;
        self.peers
            .iter()
            .flatten()
            .filter(|q| {
                q.slot != o
                    && !q.choked
                    && !q.snubbed
                    && q.holds(p)
                    && !pc
                        .outpaced
                        .iter()
                        .any(|x| x.0 == q.slot && x.1 >= TAKEOVER_LOSSES)
                    && !self.parole_barred(p, q.origin)
            })
            .filter_map(|q| eta(q, whole).map(|e| (e, q.slot)))
            .filter(|&(e, _)| e * 4.0 <= mine && mine - e >= 1.0)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, slot)| slot)
    }

    /// A takeover of parole piece `p` by slot `o` was lost (`Piece::outpaced`).
    fn parole_slot_loss(&mut self, p: usize, o: PeerSlot) {
        let pc = &mut self.pieces[p];
        match pc.outpaced.iter_mut().find(|x| x.0 == o) {
            Some(x) => x.1 = x.1.saturating_add(1),
            None => pc.outpaced.push((o, 1)),
        }
    }

    /// `n` takeovers of parole piece `p` by `origin` were lost.
    fn parole_loss(&mut self, p: usize, origin: SocketAddr, n: u8) {
        if n == 0 {
            return;
        }
        let piece = p as u32;
        match self
            .parole_lost
            .iter_mut()
            .find(|l| l.piece == piece && l.origin == origin)
        {
            Some(l) => l.n = l.n.saturating_add(n),
            None => self.parole_lost.push(Loss { piece, origin, n }),
        }
    }

    /// Origin `origin` takes parole piece `p` over no more: it lost
    /// [`TAKEOVER_LOSSES`] takeovers of it, or a peer known by its IP alone
    /// (port 0) did. Only takeovers lost by a peer that then left, and
    /// generations that failed, are counted: a peer that is choked or taken
    /// over and stays answers by its slot alone (`Piece::outpaced`), so its
    /// rechokes bar no one else behind the same IP. Other ports of the IP are
    /// not folded in: honest NAT neighbours each announce their own, and a
    /// peer that announces a new one on each connection reconnects into a
    /// slot that keeps its losses (the lowest free one, its own), or holds
    /// its old connections open to get a fresh one, which the peer cap bounds.
    pub(crate) fn parole_barred(&self, p: usize, origin: SocketAddr) -> bool {
        let (mut mine, mut ip) = (0u32, 0u32);
        for l in self.parole_lost.iter().filter(|l| l.piece as usize == p) {
            if l.origin.ip() != origin.ip() {
                continue;
            }
            let n = u32::from(l.n);
            if l.origin == origin {
                mine += n;
            }
            if l.origin.port() == 0 {
                ip += n;
            }
        }
        let k = u32::from(TAKEOVER_LOSSES);
        mine >= k || ip >= k
    }
}
