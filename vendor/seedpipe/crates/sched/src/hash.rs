//! Incremental hashing (§7 step 5): prefix chunks go to the hash pool, one job per
//! piece; a small tail is finished inline by the actor. Success publishes the piece;
//! failure resets it with gen + 1 and strikes the contributors (bans per §7).

use seedpipe_types::{BLOCK_LEN, Gen, PieceIdx, SlabBudget, Tick};
use smallvec::SmallVec;

use crate::api::{Command, DropReason};
use crate::piece::{NO_AUX, PState};
use crate::{Scheduler, violation};

/// Sole-contributor failures before a ban.
const BAN_SOLE: u32 = 2;

impl Scheduler {
    /// Emit the next hash job for piece `p` if one is due and none is in flight.
    pub(crate) fn maybe_hash(&mut self, p: usize, out: &mut Vec<Command>) {
        let size = self.geom.piece_size(PieceIdx(p as u32));
        let start = p * self.lay.bpp;
        let pc = &mut self.pieces[p];
        if !matches!(pc.st, PState::Partial | PState::Hashing) || pc.hash_inflight {
            return;
        }
        while pc.prefix < pc.nblocks && self.have.get(start + pc.prefix as usize) {
            pc.prefix += 1;
        }
        let prefix_bytes = (pc.prefix as u64 * BLOCK_LEN as u64).min(size as u64) as u32;
        let piece = PieceIdx(p as u32);
        if pc.nrecv == pc.nblocks {
            pc.st = PState::Hashing;
            let tail = size.saturating_sub(pc.hash_upto);
            pc.hash_inflight = true;
            out.push(Command::Hash {
                piece,
                generation: pc.generation,
                from: pc.hash_upto,
                to: size,
                inline_finish: tail <= self.cfg.inline_hash_max,
            });
        } else if prefix_bytes.saturating_sub(pc.hash_upto) >= self.cfg.hash_chunk_min {
            pc.hash_inflight = true;
            out.push(Command::Hash {
                piece,
                generation: pc.generation,
                from: pc.hash_upto,
                to: prefix_bytes,
                inline_finish: false,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_hash(
        &mut self,
        piece: PieceIdx,
        generation: Gen,
        upto: u32,
        verdict: Option<bool>,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let p = piece.usize();
        let Some(pc) = self.pieces.get_mut(p) else {
            return;
        };
        // Stale generation or no job in flight: a result for memory that no longer
        // exists. Drop it.
        if pc.generation != generation
            || !matches!(pc.st, PState::Partial | PState::Hashing)
            || !pc.hash_inflight
        {
            return;
        }
        pc.hash_inflight = false;
        let size = self.geom.piece_size(piece);
        pc.hash_upto = pc.hash_upto.max(upto.min(size));
        match verdict {
            Some(true) if pc.st == PState::Hashing => self.publish(p, now, out),
            Some(false) => self.hash_failed(p, now, budget, out),
            _ => self.maybe_hash(p, out),
        }
    }

    fn publish(&mut self, p: usize, now: Tick, out: &mut Vec<Command>) {
        let pc = &mut self.pieces[p];
        if pc.nrecv != pc.nblocks {
            violation!(
                self,
                "I2: publishing piece {p} with {} of {} blocks",
                pc.nrecv,
                pc.nblocks
            );
            return;
        }
        pc.st = PState::Verified;
        pc.mixed_fails = 0;
        pc.passed.clear();
        pc.turns_since = 0;
        pc.heir = None;
        pc.outpaced.clear();
        pc.verified_at = now;
        pc.last_access = now;
        pc.ever_read = false;
        let a = std::mem::replace(&mut pc.aux, NO_AUX);
        let generation = pc.generation;
        self.parole_lost.retain(|l| l.piece as usize != p);
        for q in self.peers.iter_mut().flatten() {
            q.parole_lost.retain(|x| x.0 as usize != p);
        }
        #[cfg(any(test, feature = "sim"))]
        {
            pc.published = Some(generation);
        }
        self.aux.release(a);
        self.pver.set(p, true);
        self.popen.set(p, false);
        if let Some(i) = self.partials.iter().position(|&x| x as usize == p) {
            self.partials.swap_remove(i);
        }
        self.resident.push(p as u32);
        self.stats.pieces_verified += 1;
        out.push(Command::Publish {
            piece: PieceIdx(p as u32),
            generation,
        });
        let mut any = false;
        for r in &mut self.readers {
            if r.waiting.is_some_and(|(w, _)| w.usize() == p) {
                r.waiting = None;
                r.ladder = 0;
                any = true;
            }
        }
        if any {
            self.clear_boosts();
        }
        self.sync_evictable_piece(p, out);
        // A protected piece that verified can still be a critical piece's last-resort
        // victim: offer peers whose last fill ran out of memory again.
        if self.mem_blocked
            && !self.dirty_all
            && !self.pieces[p].evictable
            && self.last_resort_rank(p as u32, true).is_some()
        {
            self.dirty_all = true;
        }
    }

    fn hash_failed(
        &mut self,
        p: usize,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let (contrib, departed) = self
            .aux
            .get(self.pieces[p].aux)
            .map(|a| (a.contrib.clone(), a.departed_contributor))
            .unwrap_or_default();
        self.stats.pieces_failed += 1;
        let sole = contrib.len() == 1 && !departed;
        let mut ban: SmallVec<[usize; 4]> = SmallVec::new();
        let mut strike: SmallVec<[seedpipe_types::PeerSlot; 4]> = SmallVec::new();
        for c in &contrib {
            let s = c.0 as usize;
            if let Some(Some(pr)) = self.peers.get_mut(s) {
                if sole {
                    pr.strikes_sole += 1;
                    if pr.strikes_sole >= BAN_SOLE {
                        ban.push(s);
                    }
                }
                strike.push(*c);
            }
        }
        self.parole_failed(p, if sole { contrib.first().copied() } else { None });
        self.drop_piece(p, now, budget, out);
        if !sole {
            let pc = &mut self.pieces[p];
            pc.mixed_fails = pc.mixed_fails.saturating_add(1);
        }
        self.stats.resets += 1;
        out.push(Command::Reset {
            piece: PieceIdx(p as u32),
            new_generation: self.pieces[p].generation,
            strike,
        });
        for s in ban {
            out.push(Command::Disconnect {
                peer: seedpipe_types::PeerSlot(s as u32),
                why: DropReason::BadData,
            });
            self.stats.bans += 1;
            self.remove_peer(s);
        }
    }
}
