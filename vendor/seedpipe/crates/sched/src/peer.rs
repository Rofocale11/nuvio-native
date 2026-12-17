//! Peer state: bitfield, choke state, requests on the wire, rate and latency
//! estimates, pipeline depth (BDP with slow start) and the snub rules (§8).

use std::collections::VecDeque;
use std::net::SocketAddr;

use seedpipe_types::{BLOCK_LEN, BitSet, BlockKey, Gen, PeerSlot, Tick, ticks};
use smallvec::SmallVec;

use crate::NEVER;
use crate::api::SchedConfig;

/// Blocks a peer must have delivered before its rate counts as a sample.
pub(crate) const MIN_RATE_BLOCKS: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReqState {
    /// Counts towards depth; may time out or trigger a duplicate when late.
    Live,
    /// Timed out and reassigned; kept open so a late arrival is still accepted.
    TimedOut,
    /// We sent Cancel; kept only to measure whether the peer honours cancels and so
    /// the same block is not requested from this peer twice (I7).
    Cancelled,
}

/// One request in a peer's list, in the order it was emitted.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WireReq {
    pub key: BlockKey,
    pub generation: Gen,
    pub len: u32,
    pub sent_at: Tick,
    /// Another live request was queued ahead of this one.
    pub queued: bool,
    /// Live: timeout. TimedOut/Cancelled: when the entry is dropped.
    pub due: Tick,
    /// When a late critical/urgent request gets a duplicate (`NEVER` = no check).
    pub dup_at: Tick,
    pub state: ReqState,
    /// Known to have left the outbox (else a Retract is free).
    pub on_wire: bool,
    pub critical: bool,
    /// When a Cancel for it was sent (0 = never).
    pub cancelled_at: Tick,
}

/// Bandwidth max-filter bucket.
const BW_BUCKET: Tick = 5_000_000;
/// The saturated-rate counters halve once they cover more than this.
const SAT_WINDOW: Tick = 10_000_000;

/// Exponentially decaying byte counter with start-up bias correction.
///
/// `acc` decays with time constant tau and grows by bytes/tau, so in steady state it
/// equals the byte rate. Dividing by `1 - exp(-elapsed/tau)` removes the low bias of
/// the first few tau, so a fresh peer's rate is usable after a handful of blocks.
#[derive(Clone, Debug)]
pub(crate) struct RateEst {
    acc: f64,
    last: Tick,
    start: Tick,
    started: bool,
    tau_us: f64,
}

impl RateEst {
    pub fn new(tau: Tick) -> Self {
        Self {
            acc: 0.0,
            last: 0,
            start: 0,
            started: false,
            tau_us: tau.max(1) as f64,
        }
    }

    /// Start measuring (the first request went out).
    pub fn start(&mut self, now: Tick) {
        if !self.started {
            self.started = true;
            self.start = now;
            self.last = now;
        }
    }

    pub fn add(&mut self, now: Tick, bytes: u64) {
        self.start(now);
        if now > self.last {
            self.acc *= (-((now - self.last) as f64) / self.tau_us).exp();
            self.last = now;
        }
        self.acc += bytes as f64 * 1e6 / self.tau_us;
    }

    /// Bytes per second at `now`.
    pub fn get(&self, now: Tick) -> f64 {
        if !self.started {
            return 0.0;
        }
        let dt = now.saturating_sub(self.last) as f64;
        let a = self.acc * (-dt / self.tau_us).exp();
        let elapsed = now.saturating_sub(self.start) as f64;
        let corr = 1.0 - (-elapsed / self.tau_us).exp();
        if corr < 1e-9 { 0.0 } else { a / corr }
    }

    /// Test helper: pretend a long steady history at `rate` bytes/s.
    #[cfg(test)]
    pub fn force(&mut self, rate: f64, now: Tick) {
        self.started = true;
        self.start = 0;
        self.last = now;
        let corr = 1.0 - (-(now as f64) / self.tau_us).exp();
        self.acc = rate * corr;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Peer {
    pub slot: PeerSlot,
    pub has: BitSet,
    pub have_all: bool,
    pub fast: bool,
    pub reqq: u16,
    /// The peer is choking us, and since when (it starts choked when it joins).
    pub choked: bool,
    pub choked_since: Tick,
    /// When the peer joined (replacement grace).
    pub joined_at: Tick,
    /// Who the peer is across connections (`Event::PeerJoined::origin`, IP
    /// canonical).
    pub origin: SocketAddr,
    /// Takeovers of parole pieces this connection lost while connected (piece,
    /// count): what it adds to its origin when it leaves (`parole_left`). Its
    /// slot's count (`Piece::outpaced`) may include losses of an earlier peer
    /// in the slot, which are not its own.
    pub parole_lost: SmallVec<[(u32, u8); 1]>,
    /// We told the peer we are interested.
    pub interested: bool,
    pub unchoked_since: Tick,
    pub reqs: VecDeque<WireReq>,
    /// Live entries and their bytes; critical live entries.
    pub live: u32,
    pub live_bytes: u64,
    pub crit_live: u32,
    /// Which fill rounds an odd room's extra slot up to the prober's index
    /// ranges (they share the room with the urgent window).
    pub hint_turn: bool,
    /// Live plus timed-out entries.
    pub open_entries: u32,
    pub rate: RateEst,
    /// Windowed max of `rate` (two 5 s buckets): the bandwidth the peer has shown.
    /// Pipeline depth uses it, so gaps where we had nothing to ask (app-limited)
    /// do not shrink the pipe and starve a fast peer.
    bw: [f64; 2],
    bw_epoch: Tick,
    pub blocks_recv: u64,
    pub base_lat: Option<Tick>,
    pub rtt: Option<Tick>,
    pub slow_start: bool,
    pub ss_depth: u32,
    pub ss_epoch_start: Tick,
    pub ss_epoch_rate: f64,
    /// `blocks_recv`, `live` and the depth before that step's doubling when
    /// the slow-start epoch began (`SchedConfig::slow_start_drain`).
    pub ss_epoch_blocks: u64,
    pub ss_epoch_live: u32,
    pub ss_epoch_depth: u32,
    /// The last decided epoch held `slow_start_drain` of its depth and did
    /// not deliver it.
    pub ss_undrained: bool,
    pub timeouts_no_data: u32,
    pub snubbed: bool,
    pub last_block_at: Tick,
    /// When the live count last went from 0 to 1 (snub-by-silence clock).
    pub busy_since: Tick,
    pub cancels: u32,
    pub cancelled_arrived: u32,
    pub strikes_sole: u32,
    /// Lower bound of this peer's earliest timer; exact after `peer_timers`.
    pub next_due: Tick,
    /// eta snapshot for the slow-peer rule (`None` = unsampled).
    pub eta_snap: Option<Tick>,
    /// `cap_rate` when `eta_snap` was taken (whole-piece cost in the slow rule).
    pub snap_rate: f64,
    /// `live_bytes` when `eta_snap` was taken: with `slow_eta_own`, what the
    /// peer was given since then counts in its own eta.
    pub snap_live: u64,
    /// When `eta_snap` was taken, the bandwidth-delay product reached the
    /// protocol ceiling (`hard_max`): the peer is window-limited.
    pub snap_capped: bool,
    /// When `eta_snap` was taken, fewer requests than the fill depth were live:
    /// the peer had room for work. Only a peer with room is worth holding a
    /// block back for (slow rule); a saturated one would only queue it, while
    /// the slow peer's capacity goes unused.
    pub snap_room: bool,
    /// The fill depth when `eta_snap` was taken: the most blocks one fill hands
    /// the peer, so the least a large piece charges it in the slow rule
    /// (`slow_share_bytes`).
    pub snap_depth: u32,
    /// Saturated rate (`sat_rate`): bytes that arrived, and time spent, while
    /// we kept the peer at depth; halved when the time passes 10 s. `sat_on`
    /// is whether it was at depth at `sat_mark`, the last bookkeeping point.
    sat_bytes: u64,
    sat_time: Tick,
    sat_mark: Tick,
    sat_on: bool,
    /// Watchdog depth boost (holder of a piece a reader has waited on > 1 s).
    pub boost: bool,
    /// Piece of the last readahead block sent to this peer (piece affinity).
    pub affinity: Option<u32>,
    pub dirty: bool,
    /// Blocks whose cancelled or timed-out request we stopped tracking, oldest
    /// first (fast-extension peers only, bounded). Such a peer still answers each
    /// with a reject; matching that late reject to a newer live request of the
    /// same block would drop it and request the block from this peer twice.
    pub forgotten: VecDeque<BlockKey>,
}

/// Most forgotten requests remembered per peer for late rejects.
pub const FORGOTTEN_MAX: usize = 64;

impl Peer {
    pub fn new(
        slot: PeerSlot,
        has: BitSet,
        have_all: bool,
        fast: bool,
        reqq: u16,
        now: Tick,
        cfg: &SchedConfig,
    ) -> Self {
        let depth_cap = (cfg.depth_max_blocks + cfg.critical_overshoot_blocks) as usize;
        Self {
            slot,
            has,
            have_all,
            fast,
            reqq: if reqq == 0 { 250 } else { reqq },
            choked: true,
            choked_since: now,
            joined_at: now,
            origin: SocketAddr::from(([0, 0, 0, 0], 0)),
            parole_lost: SmallVec::new(),
            interested: false,
            unchoked_since: now,
            reqs: VecDeque::with_capacity(depth_cap.min(64)),
            live: 0,
            live_bytes: 0,
            crit_live: 0,
            hint_turn: false,
            open_entries: 0,
            rate: RateEst::new(cfg.peer_rate_tau),
            bw: [0.0; 2],
            bw_epoch: 0,
            blocks_recv: 0,
            base_lat: None,
            rtt: None,
            slow_start: true,
            ss_depth: cfg.depth_start_blocks.max(1),
            ss_epoch_start: now,
            ss_epoch_rate: 0.0,
            ss_epoch_blocks: 0,
            ss_epoch_live: 0,
            ss_epoch_depth: cfg.depth_start_blocks.max(1),
            ss_undrained: false,
            timeouts_no_data: 0,
            snubbed: false,
            last_block_at: now,
            busy_since: now,
            cancels: 0,
            cancelled_arrived: 0,
            strikes_sole: 0,
            next_due: NEVER,
            eta_snap: None,
            snap_rate: 1.0,
            snap_live: 0,
            snap_capped: false,
            snap_room: false,
            snap_depth: 0,
            sat_bytes: 0,
            sat_time: 0,
            sat_mark: now,
            sat_on: false,
            boost: false,
            affinity: None,
            dirty: false,
            forgotten: VecDeque::new(),
        }
    }

    pub fn holds(&self, piece: usize) -> bool {
        self.have_all || self.has.get(piece)
    }

    pub fn sampled(&self) -> bool {
        self.blocks_recv >= MIN_RATE_BLOCKS && self.base_lat.is_some()
    }

    /// Holds every piece of the torrent.
    pub fn seed(&self) -> bool {
        self.have_all || self.has.all()
    }

    /// Saturated-rate bookkeeping, at an arrival of `bytes` and whenever the
    /// live count may have changed: the time since the last call, and what
    /// arrived, count only if the peer was at depth (half its fill depth, at
    /// least `depth_min_blocks` live) at the last call. A peer the fill
    /// starved then shows no rate, rather than a low one.
    pub fn sat_note(&mut self, now: Tick, bytes: u64, cfg: &SchedConfig) {
        if self.sat_on {
            self.sat_time += now.saturating_sub(self.sat_mark);
            self.sat_bytes += bytes;
            if self.sat_time > SAT_WINDOW {
                self.sat_time /= 2;
                self.sat_bytes /= 2;
            }
        }
        self.sat_mark = self.sat_mark.max(now);
        let full = cfg.depth_min_blocks.max(self.fill_depth(cfg, now) / 2);
        self.sat_on = !self.choked && self.live >= full;
    }

    /// Bytes per second while we kept the peer at depth, once it has been at
    /// depth for `turnover_sat_min`.
    pub fn sat_rate(&self, cfg: &SchedConfig) -> Option<f64> {
        (self.sat_time >= cfg.turnover_sat_min.max(1))
            .then(|| self.sat_bytes as f64 * 1e6 / self.sat_time as f64)
    }

    /// Test helper: a saturated history at `rate` over `secs` seconds.
    #[cfg(test)]
    pub fn force_sat(&mut self, rate: f64, secs: u64) {
        self.sat_time = ticks::secs(secs);
        self.sat_bytes = (rate * secs as f64) as u64;
    }

    /// Protocol ceiling: min(reqq, 250).
    pub fn hard_max(&self, cfg: &SchedConfig) -> u32 {
        (self.reqq as u32).min(cfg.depth_max_blocks).max(1)
    }

    /// How many requests may be live at once without overflowing the queue the
    /// peer advertised (`reqq`). That queue holds what the peer has not finished
    /// serving; about `rate × base_lat` of ours, less the block being served, are
    /// on the wire instead (asked, or answered and on their way). An unsampled
    /// peer gets `reqq` itself.
    pub fn queue_room(&self, now: Tick) -> u32 {
        let wire = if self.sampled() {
            let lat = ticks::as_secs_f64(self.base_lat.unwrap_or(0));
            ((self.rate.get(now) * lat / BLOCK_LEN as f64) as u32).saturating_sub(1)
        } else {
            0
        };
        u32::from(self.reqq).saturating_add(wire)
    }

    /// depth_bytes = clamp(rate * (base_lat + 50 ms) * 1.5, 64 KiB, min(reqq, 250) * 16 KiB),
    /// in blocks.
    /// Record a bandwidth sample after an arrival.
    pub fn note_bw(&mut self, now: Tick) {
        if now.saturating_sub(self.bw_epoch) >= BW_BUCKET {
            self.bw = [self.bw[1], 0.0];
            self.bw_epoch = now;
        }
        self.bw[1] = self.bw[1].max(self.rate.get(now));
    }

    /// Test helper: a steady history at `rate`, the shown capacity included.
    #[cfg(test)]
    pub fn force_rate(&mut self, rate: f64, now: Tick) {
        self.rate.force(rate, now);
        self.bw = [rate; 2];
        self.bw_epoch = now;
    }

    /// The best bandwidth shown over the last two buckets of arrivals. The buckets
    /// rotate on arrivals only, so idle time (nothing asked) does not age it: the
    /// capacity a peer showed while busy still holds when a seek needs it.
    pub fn bw_max(&self, _now: Tick) -> f64 {
        self.bw[0].max(self.bw[1])
    }

    /// Rate for planning (depth, eta): the live estimate, or the shown capacity if
    /// higher (the live estimate decays while we have nothing to ask).
    pub fn cap_rate(&self, now: Tick) -> f64 {
        self.rate.get(now).max(self.bw_max(now))
    }

    pub fn bdp_blocks(&self, cfg: &SchedConfig, now: Tick) -> u32 {
        let hard = self.hard_max(cfg);
        let lat = ticks::as_secs_f64(self.base_lat.unwrap_or(0) + cfg.depth_lat_pad);
        let bytes = self.cap_rate(now) * lat * cfg.depth_bdp_mult;
        let blocks = (bytes / BLOCK_LEN as f64) as u32;
        blocks.clamp(cfg.depth_min_blocks.min(hard), hard)
    }

    /// Whether the peer seems to ignore Cancel: more than half of its cancelled
    /// blocks arrived later than a Cancel could have stopped them.
    pub fn ignores_cancel(&self) -> bool {
        self.cancels >= 8 && self.cancelled_arrived * 2 > self.cancels
    }

    /// Depth for the bulk fill (urgent, readahead, index classes): the watchdog
    /// boost is for the piece a reader waits on (critical and duplicate work), not
    /// for readahead a boosted slow holder would sit on.
    pub fn fill_depth(&self, cfg: &SchedConfig, now: Tick) -> u32 {
        let hard = self.hard_max(cfg);
        let mut d = if self.snubbed {
            1
        } else if self.slow_start || !self.sampled() {
            self.ss_depth
        } else {
            self.bdp_blocks(cfg, now)
        };
        if self.ignores_cancel() && !self.snubbed {
            d = (d / 2).max(1);
        }
        d.min(hard).max(1)
    }

    /// Current depth in blocks (with the watchdog boost).
    pub fn depth(&self, cfg: &SchedConfig, now: Tick) -> u32 {
        let hard = self.hard_max(cfg);
        let mut d = if self.snubbed {
            1
        } else if self.slow_start || !self.sampled() {
            self.ss_depth
        } else {
            self.bdp_blocks(cfg, now)
        };
        if self.ignores_cancel() && !self.snubbed {
            d = (d / 2).max(1);
        }
        if self.boost && !self.snubbed {
            d += cfg.critical_overshoot_blocks;
        }
        d.min(
            hard + if self.boost {
                cfg.critical_overshoot_blocks
            } else {
                0
            },
        )
        .max(1)
    }

    /// eta of one more block: base_lat + (on_wire + extra + 16 KiB) / rate.
    pub fn eta(&self, now: Tick, extra: u64) -> Option<Tick> {
        if !self.sampled() {
            return None;
        }
        let rate = self.cap_rate(now).max(1.0);
        let q = (self.live_bytes + extra + BLOCK_LEN as u64) as f64;
        Some(self.base_lat.unwrap_or(0) + (q / rate * 1e6) as Tick)
    }

    pub fn timeout(&self, cfg: &SchedConfig) -> Tick {
        let rtt = self.rtt.unwrap_or(cfg.initial_rtt) as f64;
        ((rtt * cfg.req_timeout_rtt_mult) as Tick).clamp(cfg.req_timeout_min, cfg.req_timeout_max)
    }

    /// Latency sample from an arrival: rtt EWMA (1/8) and the min-filtered base latency
    /// (drops at once, rises by 1/16 of the gap so a route change is followed slowly).
    pub fn sample_latency(&mut self, now: Tick, e: &WireReq) {
        let lat = now.saturating_sub(e.sent_at);
        self.rtt = Some(match self.rtt {
            None => lat,
            Some(r) => (r as i64 + (lat as i64 - r as i64) / 8).max(0) as Tick,
        });
        // Subtracting estimated queue time can understate latency when delivery
        // is app-limited. Keep the baseline from unqueued requests once sampled.
        if e.queued && self.base_lat.is_some() {
            return;
        }
        self.base_lat = Some(match self.base_lat {
            None => lat,
            Some(b) if lat < b => lat,
            Some(b) => b + (lat - b) / 16,
        });
    }

    /// Slow start: double the depth once per round trip. Without
    /// `slow_start_drain`, while the rate keeps growing. With it, while the
    /// peer drains its window: it delivered that share of the depth within
    /// one unqueued round trip (`base_lat`), and the rate decides only at the
    /// depth's ceiling (below it the estimate, an average since the first
    /// request, grows by `slow_start_growth` per round trip by a hair or not
    /// at all once a doubling's blocks come back a round trip late). An epoch
    /// is judged against the depth its requests went out under
    /// (`ss_epoch_depth`), so a peer is doubled once more before the window it
    /// cannot drain is seen: it leaves holding up to four times the last depth
    /// it drained. A peer that held that share and did not deliver it, twice
    /// running (one such epoch can be an accident of where its blocks fell),
    /// is past its bandwidth-delay product and leaves slow start; an epoch in
    /// which we kept it under that share decides nothing. The first step only
    /// starts the count, so the depth doubles one round trip later than under
    /// the rate rule alone (doubling unseen there gave every slow newcomer 16
    /// blocks).
    pub fn slow_start_step(&mut self, cfg: &SchedConfig, now: Tick) {
        if !self.slow_start {
            return;
        }
        let drain = cfg.slow_start_drain > 0.0;
        // The measured round trip grows with the peer's queue, so a slow
        // peer's epoch would stretch until it had drained any depth.
        let epoch = match self.base_lat {
            Some(base) if drain => base,
            _ => self.rtt.unwrap_or(cfg.initial_rtt),
        }
        .max(1);
        let elapsed = now.saturating_sub(self.ss_epoch_start);
        if elapsed < epoch {
            return;
        }
        let r = self.rate.get(now);
        let hard = self.hard_max(cfg);
        let first = self.ss_epoch_rate <= 0.0;
        let had = self.ss_depth;
        let growing = first || r >= self.ss_epoch_rate * cfg.slow_start_growth;
        if !drain {
            if growing {
                self.ss_depth = (self.ss_depth * 2).min(hard);
            } else {
                self.slow_start = false;
            }
        } else if !first {
            // Blocks per epoch, however late this step comes.
            let got =
                (self.blocks_recv - self.ss_epoch_blocks) as f64 * epoch as f64 / elapsed as f64;
            let need = self.ss_epoch_depth.min(had).min(hard) as f64 * cfg.slow_start_drain;
            if got >= need {
                self.ss_undrained = false;
                if had < hard || growing {
                    self.ss_depth = (had * 2).min(hard);
                } else {
                    self.slow_start = false;
                }
            } else if self.ss_epoch_live as f64 >= need {
                if self.ss_undrained {
                    self.slow_start = false;
                }
                self.ss_undrained = true;
            }
        }
        self.ss_epoch_start = now;
        self.ss_epoch_rate = r;
        self.ss_epoch_blocks = self.blocks_recv;
        self.ss_epoch_live = self.live;
        self.ss_epoch_depth = had;
    }

    /// Find the entry for `key` (and `generation` if given). Arrivals and rejects prove
    /// that every earlier request already left the outbox.
    pub fn find(&mut self, key: BlockKey, generation: Option<Gen>) -> Option<usize> {
        let i = self
            .reqs
            .iter()
            .position(|e| e.key == key && generation.is_none_or(|g| g == e.generation))?;
        for e in self.reqs.iter_mut().take(i + 1) {
            e.on_wire = true;
        }
        Some(i)
    }

    /// Whether any entry (cancelled ones included) for `key` of `generation` exists.
    pub fn has_entry(&self, key: BlockKey, generation: Gen) -> bool {
        self.reqs
            .iter()
            .any(|e| e.key == key && e.generation == generation)
    }

    /// Remove entry `i` and fix the peer-side counters.
    pub fn remove_at(&mut self, i: usize) -> Option<WireReq> {
        let e = self.reqs.remove(i)?;
        match e.state {
            ReqState::Live => {
                self.live -= 1;
                self.live_bytes -= e.len as u64;
                self.crit_live -= e.critical as u32;
                self.open_entries -= 1;
            }
            ReqState::TimedOut => self.open_entries -= 1,
            ReqState::Cancelled => {}
        }
        Some(e)
    }

    /// Turn a live entry into a timed-out one (peer side).
    pub fn mark_timed_out(&mut self, i: usize, expire: Tick) {
        if let Some(e) = self.reqs.get_mut(i)
            && e.state == ReqState::Live
        {
            e.state = ReqState::TimedOut;
            e.due = expire;
            e.dup_at = NEVER;
            self.live -= 1;
            self.live_bytes -= e.len as u64;
            self.crit_live -= e.critical as u32;
        }
    }

    /// Turn a live or timed-out entry into a cancelled one (peer side).
    pub fn mark_cancelled(&mut self, i: usize, expire: Tick, now: Tick) {
        if let Some(e) = self.reqs.get_mut(i) {
            match e.state {
                ReqState::Live => {
                    self.live -= 1;
                    self.live_bytes -= e.len as u64;
                    self.crit_live -= e.critical as u32;
                    self.open_entries -= 1;
                }
                ReqState::TimedOut => self.open_entries -= 1,
                ReqState::Cancelled => return,
            }
            e.state = ReqState::Cancelled;
            e.cancelled_at = now;
            e.due = expire;
            e.dup_at = NEVER;
            self.cancels += 1;
            // Forget old history slowly so a peer can recover from the halving.
            if self.cancels >= 256 {
                self.cancels /= 2;
                self.cancelled_arrived /= 2;
            }
        }
    }

    /// Recompute `next_due` exactly from the entries and the peer-level rules.
    pub fn recompute_due(&mut self, cfg: &SchedConfig) {
        let mut next = NEVER;
        for e in &self.reqs {
            next = next.min(e.due);
            if e.state == ReqState::Live {
                next = next.min(e.dup_at);
            }
        }
        next = next.min(self.snub_due(cfg)).min(self.idle_due(cfg));
        self.next_due = next;
    }

    /// 15 s without a block while requests are outstanding.
    pub fn snub_due(&self, cfg: &SchedConfig) -> Tick {
        if self.live == 0 || self.snubbed {
            NEVER
        } else {
            self.last_block_at.max(self.busy_since) + cfg.snub_after
        }
    }

    /// Whether a fresh connection is likely worth more than this peer: it has been
    /// connected for `replace_after` and, all that time, choked us; or it is
    /// snubbed; or it holds nothing we lack (`wants_any` false).
    pub fn useless(&self, cfg: &SchedConfig, now: Tick, wants_any: bool) -> bool {
        let after = cfg.replace_after;
        now.saturating_sub(self.joined_at) >= after
            && (self.snubbed
                || !wants_any
                || (self.choked && now.saturating_sub(self.choked_since) >= after))
    }

    /// 60 s unchoked with requests open and no data.
    pub fn idle_due(&self, cfg: &SchedConfig) -> Tick {
        if self.choked || self.open_entries == 0 {
            NEVER
        } else {
            self.unchoked_since.max(self.last_block_at) + cfg.idle_disconnect
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_arrival_does_not_lower_measured_base_latency() {
        let mut peer = Peer::new(
            PeerSlot(0),
            BitSet::full(1),
            true,
            true,
            250,
            0,
            &SchedConfig::default(),
        );
        let mut request = WireReq {
            key: BlockKey::new(0, 0),
            generation: Gen(0),
            len: BLOCK_LEN,
            sent_at: ticks::secs(1),
            queued: false,
            due: NEVER,
            dup_at: NEVER,
            state: ReqState::Live,
            on_wire: true,
            critical: true,
            cancelled_at: 0,
        };
        let first_arrival = request.sent_at + ticks::ms(50);
        peer.sample_latency(first_arrival, &request);

        request.queued = true;
        let queued_arrival = request.sent_at + ticks::ms(90);
        peer.sample_latency(queued_arrival, &request);

        assert_eq!(peer.base_lat, Some(ticks::ms(50)));
        assert_eq!(peer.rtt, Some(ticks::ms(55)));
    }

    #[test]
    fn saturated_rate_counts_only_time_at_depth() {
        let cfg = SchedConfig::default();
        let mut peer = Peer::new(PeerSlot(0), BitSet::full(1), true, true, 250, 0, &cfg);
        peer.choked = false;
        // Starved (nothing live): 5 s of trickle shows no rate at all.
        peer.sat_note(0, 0, &cfg);
        peer.sat_note(ticks::secs(5), 100_000, &cfg);
        assert_eq!(peer.sat_rate(&cfg), None);
        // At depth: 4 s at 100 kB/s.
        peer.live = 8;
        peer.sat_note(ticks::secs(5), 0, &cfg);
        peer.sat_note(ticks::secs(9), 400_000, &cfg);
        let rate = peer.sat_rate(&cfg).unwrap();
        assert!((rate - 100_000.0).abs() < 1.0, "{rate}");
        // The window halves past 10 s and keeps the rate.
        peer.sat_note(ticks::secs(19), 2_000_000, &cfg);
        let rate = peer.sat_rate(&cfg).unwrap();
        assert!((rate - 2_400_000.0 / 14.0).abs() < 1.0, "{rate}");
        assert_eq!(peer.sat_time, ticks::secs(7));
    }

    #[test]
    fn rate_estimate_is_unbiased_early() {
        let mut r = RateEst::new(ticks::secs(2));
        r.start(0);
        // 1 MB/s in 16 KiB blocks for 0.5 s.
        let mut t = 0;
        for _ in 0..32 {
            t += 16_384;
            r.add(t, 16_384);
        }
        let got = r.get(t);
        assert!((got - 1e6).abs() / 1e6 < 0.05, "rate {got}");
        // Decays when idle.
        assert!(r.get(t + ticks::secs(4)) < got);
    }
}
