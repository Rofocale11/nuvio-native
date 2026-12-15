//! Block-level duplication (§8): late critical/urgent blocks get a copy from the
//! next-best holder, critical pieces with few missing blocks go to endgame, and a
//! reader stalled over 1 s widens duplication to all holders. Every duplicate is paid
//! for by a token bucket refilled at 5% of the trailing download rate (I8). The first
//! copy wins via the store's claim CAS; the others are cancelled on arrival.
//!
//! Head rescue: while a reader is download-bound or waiting, a block of its first
//! partial critical pieces whose only copy sits on a rel-slow peer, and would
//! arrive after the reader needs it, is moved to a holder `slow_ratio` times
//! faster that would deliver it sooner: by a free retraction if the request is
//! still unsent, else raced by one copy from the bucket. A rescue never counts as a timeout, a snub or a parole strike, and
//! never touches parole pieces. For `seek_rescue` after a seek, the rescue
//! guards the reader's whole critical and urgent span.
//!
//! Re-arming (`urgent_rearm`): a request sent as readahead has no lateness
//! check. When its piece enters a reader's critical or urgent range while it
//! is the block's only copy, it gets one, due when its peer should deliver it
//! (`dup_late_fraction` slack) or at the block's deadline if that is sooner.

use seedpipe_types::{BLOCK_LEN, BlockKey, Gen, SlabBudget, Tick, ticks};
use smallvec::SmallVec;

use crate::api::Command;
use crate::peer::ReqState;
use crate::piece::{MAX_OPEN, PState};
use crate::reader::{CRIT, RState, URG};
use crate::{NEVER, Scheduler};

/// Duplicate traffic budget.
#[derive(Clone, Debug)]
pub(crate) struct TokenBucket {
    pub tokens: f64,
    last: Tick,
    /// Burst plus everything ever refilled: total duplicate bytes may not exceed it (I8).
    pub allowance: f64,
}

impl TokenBucket {
    pub fn new(burst: f64) -> Self {
        Self {
            tokens: burst,
            last: 0,
            allowance: burst,
        }
    }

    pub fn refill(&mut self, now: Tick, rate: f64, frac: f64, burst: f64) {
        if now > self.last {
            let dt = ticks::as_secs_f64(now - self.last);
            let add = (rate * frac * dt).min((burst - self.tokens).max(0.0));
            self.tokens += add;
            self.allowance += add;
            self.last = now;
        }
    }

    pub fn take(&mut self, n: u64) -> bool {
        if self.tokens >= n as f64 {
            self.tokens -= n as f64;
            true
        } else {
            false
        }
    }

    /// Time until `n` tokens are available (at least 10 ms, at most 1 s so a stalled
    /// torrent re-checks).
    pub fn wait(&self, n: u64, rate: f64, frac: f64) -> Tick {
        let need = (n as f64 - self.tokens).max(0.0);
        let per_sec = rate * frac;
        let t = if per_sec > 0.0 {
            ticks::from_secs_f64(need / per_sec)
        } else {
            ticks::secs(1)
        };
        t.clamp(ticks::ms(10), ticks::secs(1))
    }
}

/// A head block whose only open copy sits on a rel-slow peer (`rescue_head`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rescue {
    g: usize,
    slot: u32,
    key: BlockKey,
    generation: Gen,
    on_wire: bool,
    /// About how long until the slow peer delivers it.
    left: Tick,
    /// The slow peer's rate snapshot times `slow_ratio`: the least a new holder
    /// must have shown.
    min_rate: f64,
}

impl Scheduler {
    /// The rate the duplicate budget is a fraction of: the download rate, but at
    /// least the deadline floor while a reader is stalled or a head rescue is
    /// pending. During a stall the download rate collapses, exactly when
    /// duplicates are needed most.
    fn dup_rate(&self, now: Tick) -> f64 {
        let rate = self.rate_dl.get(now);
        if self.rescue_pending || self.readers.iter().any(|r| r.active() && r.ladder >= 1) {
            rate.max(self.cfg.min_rate as f64)
        } else {
            rate
        }
    }

    pub(crate) fn refill_bucket(&mut self, now: Tick) {
        let rate = self.dup_rate(now);
        self.bucket.refill(
            now,
            rate,
            self.cfg.dup_budget_fraction,
            self.cfg.dup_burst_bytes as f64,
        );
    }

    /// Extra copies allowed for a late block (more for the first 4 blocks after a seek).
    fn dup_limit(&self, key: BlockKey) -> u8 {
        let off = self.lay.offset(self.lay.gblock(key));
        let after_seek = self
            .readers
            .iter()
            .filter(|r| r.active())
            .any(|r| off >= r.seek_pos && off < r.seek_pos + 4 * BLOCK_LEN as u64);
        1 + if after_seek {
            self.cfg.dup_max_copies_after_seek
        } else {
            self.cfg.dup_max_copies
        }
    }

    /// Best eligible holder for one more copy of `key`: unchoked, not snubbed, holds the
    /// piece, has no entry for the block, has room within depth + overshoot (and the
    /// peer's advertised request queue), and a rate snapshot of at least
    /// `min_snap_rate` (0: any). Lowest eta.
    pub(crate) fn pick_holder(
        &self,
        key: BlockKey,
        generation: Gen,
        critical: bool,
        now: Tick,
        min_snap_rate: f64,
    ) -> Option<usize> {
        let p = key.piece.usize();
        let unknown = 2 * self.median_lat;
        let mut best: Option<(Tick, usize)> = None;
        for (s, pr) in self.peers.iter().enumerate() {
            let Some(pr) = pr else { continue };
            if pr.choked || pr.snubbed || !pr.holds(p) || pr.snap_rate < min_snap_rate {
                continue;
            }
            let cap =
                (pr.depth(&self.cfg, now) + self.cfg.critical_overshoot_blocks).min(pr.reqq as u32);
            if pr.live >= cap {
                continue;
            }
            if critical && !pr.sampled() && pr.crit_live >= self.cfg.unknown_peer_critical {
                continue;
            }
            if pr.has_entry(key, generation) || self.solo_blocked(s, p) {
                continue;
            }
            let eta = pr.eta(now, 0).unwrap_or(unknown + pr.crit_live as Tick);
            if best.is_none_or(|(b, _)| eta < b) {
                best = Some((eta, s));
            }
        }
        best.map(|(_, s)| s)
    }

    /// Whether any holder of piece `p` has room for a critical copy (ignoring
    /// per-block entries): the capacity half of `pick_holder`.
    fn any_room(&self, p: usize, now: Tick) -> bool {
        self.peers.iter().flatten().any(|pr| {
            !pr.choked
                && !pr.snubbed
                && pr.holds(p)
                && pr.live
                    < (pr.depth(&self.cfg, now) + self.cfg.critical_overshoot_blocks)
                        .min(pr.reqq as u32)
                && (pr.sampled() || pr.crit_live < self.cfg.unknown_peer_critical)
        })
    }

    /// Add one duplicate of `key` if tokens and a holder (of rate snapshot at
    /// least `min_snap_rate`) allow. Returns: Some(true) sent, Some(false) no
    /// holder, None no tokens.
    fn add_copy(
        &mut self,
        key: BlockKey,
        critical: bool,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
        min_snap_rate: f64,
    ) -> Option<bool> {
        let generation = self.pieces[key.piece.usize()].generation;
        let len = self.block_len(key) as u64;
        if self.bucket.tokens < len as f64 {
            return None;
        }
        let Some(s) = self.pick_holder(key, generation, critical, now, min_snap_rate) else {
            return Some(false);
        };
        if !self.bucket.take(len) {
            return None;
        }
        let g = self.lay.gblock(key);
        Some(self.emit_request(s, g, critical, true, now, budget, out))
    }

    fn block_open_copies(&self, key: BlockKey) -> Option<u8> {
        let pc = self.pieces.get(key.piece.usize())?;
        self.aux
            .get(pc.aux)?
            .blocks
            .get(key.block as usize)
            .map(|b| b.open)
    }

    /// Late-request duplicates collected by the timers.
    pub(crate) fn run_late_dups(
        &mut self,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if self.scratch_late.is_empty() {
            return;
        }
        self.refill_bucket(now);
        let late = std::mem::take(&mut self.scratch_late);
        for &(s, key, generation) in &late {
            let p = key.piece.usize();
            let g = self.lay.gblock(key);
            let pc = &self.pieces[p];
            if pc.generation != generation || pc.st != PState::Partial || self.have.get(g) {
                continue;
            }
            if !self
                .readers
                .iter()
                .any(|r| r.active() && r.wants_urgent(p as u32))
            {
                continue;
            }
            let critical = self
                .readers
                .iter()
                .any(|r| r.active() && r.ranges[CRIT].contains(&(p as u32)));
            let open = self.block_open_copies(key).unwrap_or(0);
            if open >= self.dup_limit(key).min(MAX_OPEN) {
                continue;
            }
            let sent = self.add_copy(key, critical, now, budget, out, 0.0);
            if sent != Some(true) {
                // Out of tokens: look again when the bucket has refilled. No holder
                // with room: look again in about a round trip (the timer that fired
                // has already disarmed this entry, so without this it never would).
                let wait = match sent {
                    None => self.bucket.wait(
                        self.block_len(key) as u64,
                        self.dup_rate(now),
                        self.cfg.dup_budget_fraction,
                    ),
                    _ => self.median_lat.max(ticks::ms(100)),
                };
                if let Some(Some(pr)) = self.peers.get_mut(s as usize)
                    && let Some(e) = pr
                        .reqs
                        .iter_mut()
                        .find(|e| e.key == key && e.generation == generation)
                    && e.state == ReqState::Live
                {
                    e.dup_at = now + wait;
                    pr.next_due = pr.next_due.min(e.dup_at);
                }
            }
        }
        self.scratch_late = late;
        self.scratch_late.clear();
    }

    /// Endgame and stall-widened duplicates for critical pieces. With `wide_only`,
    /// only the pieces stalled readers wait on (run before the critical push, so the
    /// piece the player is blocked on gets first claim on free depth).
    pub(crate) fn dup_pass(
        &mut self,
        now: Tick,
        wide_only: bool,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        self.refill_bucket(now);
        if self.bucket.tokens < BLOCK_LEN as f64 {
            return;
        }
        for ri in 0..self.readers.len() {
            let r = &self.readers[ri];
            if !r.active() {
                continue;
            }
            let crit = r.ranges[CRIT].clone();
            let widened = if r.ladder >= 1 {
                r.waiting.map(|(p, _)| p.0)
            } else {
                None
            };
            for p in crit {
                let pc = &self.pieces[p as usize];
                if pc.st != PState::Partial {
                    continue;
                }
                let missing = pc.nblocks - pc.nrecv;
                let wide = widened == Some(p);
                if !wide && (wide_only || missing > self.cfg.endgame_missing_blocks) {
                    continue;
                }
                let blocks = self.lay.blocks_of(p as usize, pc.nblocks);
                // The pre-pass only adds copies once every block of the waited
                // piece has a first request: unrequested blocks get first claim
                // on free depth (push_critical); the later pass adds the copies.
                if wide_only
                    && blocks
                        .clone()
                        .any(|g| !self.have.get(g) && !self.req.get(g))
                {
                    continue;
                }
                // Start with one backup. Late requests may get more copies via
                // their timers, and a stalled reader can use every holder.
                let target = if wide { MAX_OPEN } else { 2 };
                let mut b = blocks.start;
                'blocks: while let Some(g) = self.have.first_zero_in(b..blocks.end) {
                    b = g + 1;
                    let key = self.lay.key(g);
                    loop {
                        let open = self.block_open_copies(key).unwrap_or(0);
                        // Unrequested blocks belong to the critical push, not here.
                        if open == 0 || open >= target {
                            break;
                        }
                        match self.add_copy(key, true, now, budget, out, 0.0) {
                            Some(true) => {}
                            // No holder for this block. If some holder still has
                            // room, the next missing block may use it (entries are
                            // per block); if none has, stop this piece.
                            Some(false) => {
                                if !self.any_room(p as usize, now) {
                                    break 'blocks;
                                }
                                break;
                            }
                            None => return,
                        }
                    }
                }
            }
        }
    }

    /// Head rescue, at most every `eta_refresh` (see the module docs). Off with
    /// `head_rescue_pieces` 0.
    pub(crate) fn rescue_head(
        &mut self,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if (self.cfg.head_rescue_pieces == 0 && self.cfg.seek_rescue == 0) || now < self.rescue_at {
            return;
        }
        self.rescue_at = now + self.cfg.eta_refresh;
        let mut todo = std::mem::take(&mut self.scratch_rescue);
        todo.clear();
        self.collect_rescues(now, &mut todo);
        self.keep_head_pieces(&mut todo);
        self.rescue_pending = !todo.is_empty();
        if self.rescue_pending {
            self.refill_bucket(now);
            // Nearest the head first.
            todo.sort_unstable_by_key(|r| r.g);
            for r in &todo {
                if !self.rescue_one(r, now, budget, out) {
                    break;
                }
            }
        }
        self.scratch_rescue = todo;
    }

    /// Readers whose head the rescue guards: open (a paused player reads
    /// nothing), and download-bound or waiting.
    pub(crate) fn rescue_readers(&self) -> impl Iterator<Item = &crate::reader::Reader> {
        let (now, cfg) = (self.now, &self.cfg);
        self.readers.iter().filter(move |r| {
            r.st == RState::Open
                && ((cfg.head_rescue_pieces > 0 && (r.bulk || r.waiting.is_some()))
                    || r.after_seek(now, cfg))
        })
    }

    /// The pieces the rescue guards for reader `r`: its critical range, and
    /// for `seek_rescue` after a seek its urgent range too.
    fn rescue_span(&self, r: &crate::reader::Reader) -> std::ops::Range<u32> {
        let c = r.ranges[CRIT].clone();
        if r.after_seek(self.now, &self.cfg) && !r.ranges[URG].is_empty() {
            c.start..r.ranges[URG].end.max(c.end)
        } else {
            c
        }
    }

    /// Partial pieces of the guarded readers' spans, less parole pieces.
    fn rescue_pieces(&self) -> SmallVec<[u32; 8]> {
        let mut pieces = SmallVec::new();
        for r in self.rescue_readers() {
            for p in self.rescue_span(r) {
                let pc = &self.pieces[p as usize];
                if pc.st == PState::Partial && !pc.solo() && !pieces.contains(&p) {
                    pieces.push(p);
                }
            }
        }
        pieces
    }

    /// Keep the candidates of each guarded reader's first `head_rescue_pieces`
    /// pieces that have any (pieces whose blocks all sit on fast peers do not
    /// count); all of them for a reader just after a seek.
    fn keep_head_pieces(&self, todo: &mut Vec<Rescue>) {
        let mut keep: SmallVec<[u32; 8]> = SmallVec::new();
        for r in self.rescue_readers() {
            let n = if r.after_seek(self.now, &self.cfg) {
                usize::MAX
            } else {
                self.cfg.head_rescue_pieces as usize
            };
            let has = |p: &u32| todo.iter().any(|t| t.key.piece.0 == *p);
            keep.extend(self.rescue_span(r).filter(has).take(n));
        }
        todo.retain(|t| keep.contains(&t.key.piece.0));
    }

    /// Live requests for the head pieces whose only open copy sits on a rel-slow
    /// peer that would deliver them after the reader needs them (a block in
    /// time is left alone: in a supply-limited swarm a copy only takes
    /// bandwidth from other head blocks).
    fn collect_rescues(&self, now: Tick, todo: &mut Vec<Rescue>) {
        let pieces = self.rescue_pieces();
        if pieces.is_empty() {
            return;
        }
        for pr in self.peers.iter().flatten() {
            if pr.live == 0 || !self.rel_slow(pr) {
                continue;
            }
            let min_rate = pr.snap_rate * self.cfg.slow_ratio;
            // The peer serves its queue in order: bytes up to an entry over its
            // rate is about when that entry lands. The live rate falls when the
            // peer stalls, the snapshot does not.
            let rate = pr.snap_rate.min(pr.rate.get(now)).max(1.0);
            let mut ahead = 0u64;
            for e in &pr.reqs {
                if e.state != ReqState::Live {
                    continue;
                }
                ahead += e.len as u64;
                if !pieces.contains(&e.key.piece.0)
                    || e.generation != self.pieces[e.key.piece.usize()].generation
                    || self.block_open_copies(e.key) != Some(1)
                {
                    continue;
                }
                let g = self.lay.gblock(e.key);
                let left = ahead as f64 / rate;
                if left <= self.head_deadline(g) {
                    continue;
                }
                todo.push(Rescue {
                    g,
                    slot: pr.slot.0,
                    key: e.key,
                    generation: e.generation,
                    on_wire: e.on_wire,
                    left: ticks::from_secs_f64(left),
                    min_rate,
                });
            }
        }
    }

    /// Seconds until a guarded reader whose critical range holds the block's
    /// piece needs global block `g` (slow-rule deadlines,
    /// `Reader::slow_dl_secs`); a block the slow peer delivers in time is left
    /// to it. A block before the reader's position in the piece it waits on
    /// (after a seek into the middle of it) is due now: the piece cannot
    /// verify without it.
    fn head_deadline(&self, g: usize) -> f64 {
        let off = self.lay.offset(g);
        let piece = self.lay.key(g).piece.0;
        self.rescue_readers()
            .filter(|r| self.rescue_span(r).contains(&piece))
            .map(|r| r.slow_dl_secs(off, &self.cfg))
            .fold(f64::INFINITY, f64::min)
    }

    /// `urgent_rearm` (see the module docs): arm the lateness check of live
    /// requests in pieces that entered some active reader's critical or
    /// urgent span since the last call (`Reader::armed`). Run at the end of
    /// every replan; walks the request lists only when a span gained pieces.
    pub(crate) fn rearm_urgent(&mut self, now: Tick) {
        if !self.cfg.urgent_rearm {
            return;
        }
        let mut gained: SmallVec<[std::ops::Range<u32>; 4]> = SmallVec::new();
        for r in &mut self.readers {
            let span = if r.active() {
                r.ranges[CRIT].start..r.ranges[URG].end.max(r.ranges[CRIT].end)
            } else {
                0..0
            };
            if span.is_empty() {
                r.armed = 0..0;
                continue;
            }
            let old = std::mem::replace(&mut r.armed, span.clone());
            if old.is_empty() || old.end <= span.start || span.end <= old.start {
                gained.push(span);
                continue;
            }
            if span.start < old.start {
                gained.push(span.start..old.start);
            }
            if old.end < span.end {
                gained.push(old.end..span.end);
            }
        }
        if gained.is_empty() {
            return;
        }
        let (frac, floor, median) = (
            self.cfg.dup_late_fraction,
            self.cfg.dup_late_floor,
            self.median_lat,
        );
        for s in 0..self.peers.len() {
            let Some(mut pr) = self.peers.get_mut(s).and_then(Option::take) else {
                continue;
            };
            if pr.live > 0 {
                let rate = pr.cap_rate(now).max(1.0);
                let (sampled, base) = (pr.sampled(), pr.base_lat.unwrap_or(0));
                let mut ahead = 0u64;
                for e in pr.reqs.iter_mut() {
                    if e.state != ReqState::Live {
                        continue;
                    }
                    // The peer serves its queue in order (as in `collect_rescues`).
                    ahead += e.len as u64;
                    let p = e.key.piece.0;
                    if e.dup_at != NEVER
                        || !gained.iter().any(|g| g.contains(&p))
                        || e.generation != self.pieces[p as usize].generation
                        || self.have.get(self.lay.gblock(e.key))
                        || self.block_open_copies(e.key) != Some(1)
                    {
                        continue;
                    }
                    let off = self.lay.offset(self.lay.gblock(e.key));
                    let dl = self
                        .readers
                        .iter()
                        .filter(|r| r.active() && r.wants_urgent(p))
                        .map(|r| r.deadline_secs(off, &self.cfg))
                        .fold(f64::INFINITY, f64::min);
                    if !dl.is_finite() {
                        continue;
                    }
                    let left = if sampled {
                        base + (ahead as f64 / rate * 1e6) as Tick
                    } else {
                        2 * median
                    };
                    let late = left + ((left as f64 * frac) as Tick).max(floor);
                    let due = late.min(ticks::from_secs_f64(dl).max(floor));
                    e.dup_at = now + due;
                    pr.next_due = pr.next_due.min(e.dup_at);
                }
            }
            self.peers[s] = Some(pr);
        }
    }

    /// Move or race one head block, if a holder `slow_ratio` times faster would
    /// deliver it before the slow peer does. False when the bucket is empty (stop).
    fn rescue_one(
        &mut self,
        r: &Rescue,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) -> bool {
        if self.have.get(r.g)
            || self.pieces[r.key.piece.usize()].generation != r.generation
            || self.block_open_copies(r.key) != Some(1)
        {
            return true;
        }
        let Some(q) = self.pick_holder(r.key, r.generation, true, now, r.min_rate) else {
            return true;
        };
        let sooner = self
            .peers
            .get(q)
            .and_then(Option::as_ref)
            .and_then(|pr| pr.eta(now, 0))
            .is_some_and(|eta| eta < r.left);
        if !sooner {
            return true;
        }
        let s = r.slot as usize;
        let unsent = (!r.on_wire && self.cfg.rescue_retract)
            .then(|| {
                self.peers.get(s)?.as_ref()?.reqs.iter().position(|e| {
                    e.key == r.key
                        && e.generation == r.generation
                        && e.state == ReqState::Live
                        && !e.on_wire
                })
            })
            .flatten();
        if let Some(i) = unsent {
            // Free: it never left the outbox, and its slab stays reserved.
            self.drop_request(s, i, now, out);
            if self.emit_request(q, r.g, true, false, now, budget, out) {
                self.stats.rescue_retracts += 1;
            }
            return true;
        }
        match self.add_copy(r.key, true, now, budget, out, r.min_rate) {
            Some(true) => {
                self.stats.rescue_dups += 1;
                true
            }
            Some(false) => true,
            None => false,
        }
    }

    /// Earliest pending duplicate check of a peer's live requests.
    #[allow(dead_code)]
    pub(crate) fn earliest_dup(&self) -> Tick {
        self.peers
            .iter()
            .flatten()
            .flat_map(|p| p.reqs.iter())
            .filter(|e| e.state == ReqState::Live)
            .map(|e| e.dup_at)
            .min()
            .unwrap_or(NEVER)
    }
}
