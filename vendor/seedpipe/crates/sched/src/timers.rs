//! Timers: request timeouts (reassign, keep the old request open), duplicate
//! lateness checks, expiry of cancelled/timed-out entries, snub and idle rules, the
//! periodic eta snapshot, and `next_wakeup`.
//!
//! Each peer keeps a lower bound of its earliest timer (`next_due`); a turn only walks
//! the lists of peers whose bound has passed, and recomputes those bounds exactly.

use seedpipe_types::{SlabBudget, Tick, ticks};

use crate::api::{Command, DropReason};
use crate::peer::ReqState;
use crate::reader::RState;
use crate::{NEVER, Scheduler};

impl Scheduler {
    pub(crate) fn run_timers(
        &mut self,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        if self.eviction_retry_at <= now {
            self.eviction_retry_at = NEVER;
            self.dirty_all = true;
        }
        for s in 0..self.peers.len() {
            if self.peers[s].as_ref().is_some_and(|p| p.next_due <= now) {
                self.peer_timers(s, now, out);
            }
        }
        self.reader_timers(now, budget, out);
        self.run_late_dups(now, budget, out);
    }

    fn peer_timers(&mut self, s: usize, now: Tick, out: &mut Vec<Command>) {
        // Take the peer out so its list and the piece-side counters can be updated
        // together. Nothing below looks at other peers.
        let Some(mut pr) = self.peers.get_mut(s).and_then(Option::take) else {
            return;
        };
        let live_before = pr.live;
        let entries_before = pr.reqs.len();
        let mut i = 0;
        while i < pr.reqs.len() {
            let e = pr.reqs[i];
            match e.state {
                ReqState::Live if e.due <= now => {
                    // Timeout: reassign the block, keep this request open so a late
                    // arrival is still accepted.
                    let expire = e.sent_at
                        + self
                            .cfg
                            .idle_disconnect
                            .max(e.due.saturating_sub(e.sent_at));
                    pr.mark_timed_out(i, expire);
                    pr.timeouts_no_data += 1;
                    pr.slow_start = false;
                    self.stats.timeouts += 1;
                    self.stats.reassigned += 1;
                    self.aux_dec(&e, true, false, false);
                    // A parole owner that let a request time out gives the
                    // generation up: a late answer must not complete it (§7).
                    let p = e.key.piece.usize();
                    if e.generation == self.pieces[p].generation {
                        self.give_up(p, pr.slot, None);
                    }
                }
                ReqState::Live => {
                    if e.dup_at <= now {
                        self.scratch_late.push((s as u32, e.key, e.generation));
                        pr.reqs[i].dup_at = NEVER;
                    }
                }
                ReqState::TimedOut | ReqState::Cancelled if e.due <= now => {
                    pr.remove_at(i);
                    if pr.fast && (e.on_wire || e.state == ReqState::Cancelled) {
                        if pr.forgotten.len() == crate::peer::FORGOTTEN_MAX {
                            pr.forgotten.pop_front();
                        }
                        pr.forgotten.push_back(e.key);
                    }
                    if e.state == ReqState::TimedOut {
                        if e.on_wire {
                            self.stats.cancels += 1;
                            out.push(Command::Cancel {
                                peer: pr.slot,
                                key: e.key,
                            });
                        } else {
                            self.stats.retracts += 1;
                            out.push(Command::Retract {
                                peer: pr.slot,
                                key: e.key,
                            });
                        }
                    }
                    self.aux_dec(&e, false, e.state == ReqState::TimedOut, true);
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        let cfg = &self.cfg;
        if !pr.snubbed && (pr.timeouts_no_data >= cfg.snub_timeouts || pr.snub_due(cfg) <= now) {
            // Snubbed: depth 1, no critical work, until it delivers again.
            pr.snubbed = true;
            pr.slow_start = false;
            self.dirty_all = true;
            self.give_up_all(s);
        }
        let cfg = &self.cfg;
        let idle = pr.idle_due(cfg) <= now;
        pr.recompute_due(cfg);
        let slot = pr.slot;
        let freed = pr.live < live_before || pr.reqs.len() < entries_before;
        self.peers[s] = Some(pr);
        if freed {
            self.mark_dirty(s);
        }
        if idle {
            out.push(Command::Disconnect {
                peer: slot,
                why: DropReason::Idle,
            });
            self.remove_peer(s);
        }
    }

    pub(crate) fn compute_wake(&self) -> Tick {
        let mut t = self.peers_next_due().min(self.eviction_retry_at);
        for r in &self.readers {
            if let RState::Lingering(until) = r.st {
                t = t.min(until);
            }
            t = t.min(r.next_ladder_due(&self.cfg));
            // The seek window's end: the critical range narrows back then.
            if r.seek_wide
                && let Some(at) = r.seek_at
            {
                t = t.min(at.saturating_add(self.cfg.seek_rescue));
            }
            // The read-ahead gate's hold ends: the readahead opens then.
            if r.gated
                && let Some(at) = r.seek_at
            {
                t = t.min(at.saturating_add(self.cfg.seek_ra_hold));
            }
        }
        t
    }

    /// Refresh the eta snapshots behind the slow-peer rule (per peer eta and rate,
    /// `top_rate`, each reader's `plan_rate`) and the median latency used for
    /// unsampled peers, at most every `eta_refresh`. Every input of `slow_skip`
    /// but the reader's position and the judged peer's own live requests
    /// changes only here, so the fill and the I4 check agree. Returns whether
    /// it did.
    pub(crate) fn refresh_snapshots(&mut self, now: Tick) -> bool {
        if now < self.eta_refresh_at {
            return false;
        }
        self.eta_refresh_at = now + self.cfg.eta_refresh;
        let mut best: Option<Tick> = None;
        let mut fast2: [Option<(Tick, u32)>; 2] = [None, None];
        let mut top = [0.0f64; 2];
        let mut lats = std::mem::take(&mut self.scratch_ticks);
        lats.clear();
        let mut room = false;
        for p in self.peers.iter_mut().flatten() {
            p.eta_snap = p.eta(now, 0);
            p.snap_rate = p.cap_rate(now).max(1.0);
            p.snap_live = p.live_bytes;
            p.snap_capped = p.bdp_blocks(&self.cfg, now) >= p.hard_max(&self.cfg);
            let depth = p.fill_depth(&self.cfg, now);
            p.snap_room = p.live < depth;
            p.snap_depth = depth;
            p.sat_note(now, 0, &self.cfg);
            if p.sampled() && !p.choked && !p.snubbed {
                room |= p.snap_room;
                if p.snap_rate > top[0] {
                    top = [p.snap_rate, top[0]];
                } else if p.snap_rate > top[1] {
                    top[1] = p.snap_rate;
                }
            }
            if let Some(e) = p.eta_snap {
                best = Some(best.map_or(e, |b| b.min(e)));
                let slot = p.slot.0;
                if fast2[0].is_none_or(|(b, _)| e < b) {
                    fast2 = [Some((e, slot)), fast2[0]];
                } else if fast2[1].is_none_or(|(b, _)| e < b) {
                    fast2[1] = Some((e, slot));
                }
            }
            if let Some(l) = p.base_lat
                && p.sampled()
            {
                lats.push(l);
            }
        }
        if room && (!self.cfg.burst_room_ahead || self.room_ahead()) {
            self.room_at = now;
        }
        if self.cfg.seek_ra_gate > 0 && self.cfg.seek_ra_gate_max_rate > 0.0 {
            self.link_max = self.link_max.max(self.rate_dl.get(now));
        }
        if self.cfg.seek_ra_gate > 0 && self.cfg.seek_ra_gate_secs > 0.0 {
            // Peak-hold of the download rate, half-life 30 s.
            let (at, peak) = self.dl_peak;
            let keep = 0.5f64.powf(ticks::as_secs_f64(now.saturating_sub(at)) / 30.0);
            self.dl_peak = (now, (peak * keep).max(self.rate_dl.get(now)));
        }
        self.best_eta = best;
        self.fast2 = fast2;
        self.top_rate = if top[1] > 0.0 { top[1] } else { top[0] };
        let bar = self.top_rate / self.cfg.slow_ratio;
        self.fast_room =
            self.peers.iter().flatten().any(|p| {
                p.sampled() && !p.choked && !p.snubbed && p.snap_room && p.snap_rate >= bar
            });
        self.refresh_plan_rates(now);
        if !lats.is_empty() {
            let mid = lats.len() / 2;
            let (_, m, _) = lats.select_nth_unstable(mid);
            self.median_lat = (*m).max(1);
        }
        self.scratch_ticks = lats;
        // Slow flags may have changed for anyone.
        self.dirty_all = true;
        true
    }

    /// Whether a peer with room at this snapshot holds a piece no one has
    /// verified just past an open reader's readahead (`burst_room_ahead`):
    /// work a longer readahead would give it. Looks at most `ROOM_AHEAD`
    /// pieces past each reader and stops at the first such piece.
    fn room_ahead(&self) -> bool {
        const ROOM_AHEAD: u32 = 256;
        let n = self.lay.num_pieces as u32;
        let idle = |p: &&crate::peer::Peer| p.sampled() && !p.choked && !p.snubbed && p.snap_room;
        for r in self.readers.iter().filter(|r| r.st == RState::Open) {
            let from = r.ranges.iter().map(|x| x.end).max().unwrap_or(0);
            if from == 0 {
                continue;
            }
            let head = ((r.pos / self.lay.piece_len) as u32).min(from);
            let len = (from - head).clamp(1, ROOM_AHEAD);
            let to = from
                .saturating_add(len)
                .min(self.lay.piece_end_for(r.end))
                .min(n);
            for i in from..to {
                if !self.pver.get(i as usize)
                    && self
                        .peers
                        .iter()
                        .flatten()
                        .filter(idle)
                        .any(|p| p.holds(i as usize))
                {
                    return true;
                }
            }
        }
        false
    }

    /// Peak-hold of the download rate for each open download-bound reader,
    /// halving every 10 s (`Reader::plan_rate`); 0 for a paused one.
    fn refresh_plan_rates(&mut self, now: Tick) {
        let dt = now.saturating_sub(self.snap_at) as f64;
        self.snap_at = now;
        let keep = (-dt * std::f64::consts::LN_2 / ticks::secs(10) as f64).exp();
        let rate = self.rate_dl.get(now);
        for r in &mut self.readers {
            r.plan_rate = if r.bulk && r.st == RState::Open {
                rate.max(r.plan_rate * keep)
            } else {
                0.0
            };
        }
    }
}
