//! Pure, synchronous block scheduler.
//!
//! One `Scheduler` per torrent, owned by that torrent's actor. It decides which
//! 16 KiB blocks to request from which peer and when, so that every reader's next
//! bytes arrive before their deadline, while memory stays under the cap. It has no
//! I/O, no async runtime and no clock of its own, so it runs unchanged in the engine
//! and in the deterministic simulator (`seedpipe-testkit`).
//!
//! See docs/DESIGN.md §6 (memory budget and eviction), §8 (algorithms) and §10
//! (stall watchdog) for the rules implemented here.
//!
//! Module map:
//! - `piece`: piece/block state, dense block layout, aux pool
//! - `peer`: peer state, rate/latency estimates, BDP depth, slow start
//! - `reader`: reader plans, windows, want/protected ranges, seeks
//! - `fill`: critical push and the per-peer EDF fill, request emission, admission
//! - `blocks`: peer events, arrivals, rejects, cancels and retracts
//! - `burst`: the cache burst policy (the cap above its configured size)
//! - `hash`: incremental hashing, publish, reset and strikes
//! - `evict`: protection, victim choice, MarkEvictable
//! - `dup`: duplicate token bucket, late-block duplicates, endgame, head rescue
//! - `timers`: request timeouts, snub and idle rules, slow-rule snapshots,
//!   `next_wakeup`
//! - `ladder`: stall watchdog per reader
//! - `score`: which peers to drop when the engine needs room, and turnover
//!   toward fast seeders (slow peers under demand)
//! - `invariants`: I1–I8 (test and sim builds)

mod api;
mod blocks;
mod buffer;
mod burst;
mod dup;
mod evict;
mod fill;
mod hash;
#[cfg(any(test, feature = "sim"))]
mod invariants;
mod ladder;
mod parole;
mod peer;
mod piece;
mod reader;
mod score;
mod timers;

#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::sync::Arc;

pub use api::{
    Command, DropReason, Event, MediaHints, PeerInfo, Poke, ReaderInfo, SchedConfig, SchedStats,
    StallCause, StreamError, Violation,
};
pub use buffer::{AutoBuffer, BufferAsk};
pub use burst::{Burst, BurstConfig, BurstDemand, BurstState};
use seedpipe_types::{
    BitSet, BlockKey, Gen, Geometry, PeerSlot, PieceIdx, ReaderId, SlabBudget, Tick,
};

use crate::dup::TokenBucket;
use crate::peer::{Peer, RateEst};
use crate::piece::{AuxPool, Layout, Piece};
use crate::reader::{RState, Reader};

/// "No timer".
pub(crate) const NEVER: Tick = Tick::MAX;

/// Block scheduler for one torrent.
///
/// Memory accounting: the scheduler reserves slabs from the [`SlabBudget`] before it
/// emits the first `Request` touching a new slab of a piece, and releases them when it
/// emits `Reset` or `Evict`, or receives `Event::Evicted`. The caller owns the budget.
pub struct Scheduler {
    pub(crate) geom: Arc<Geometry>,
    pub(crate) cfg: SchedConfig,
    pub(crate) stats: SchedStats,
    pub(crate) lay: Layout,
    pub(crate) pieces: Vec<Piece>,
    pub(crate) aux: AuxPool,
    /// Blocks received in their piece's current generation (verified pieces: all set).
    pub(crate) have: BitSet,
    /// Blocks not received with at least one live request.
    pub(crate) req: BitSet,
    /// Pieces that are downloadable and have a block neither received nor requested.
    pub(crate) popen: BitSet,
    /// Verified pieces.
    pub(crate) pver: BitSet,
    /// Slabs reserved against the budget.
    pub(crate) slab_res: BitSet,
    /// Verified pieces (resident), and Partial/Hashing pieces.
    pub(crate) resident: Vec<u32>,
    pub(crate) partials: Vec<u32>,
    pub(crate) peers: Vec<Option<Peer>>,
    pub(crate) readers: Vec<Reader>,
    pub(crate) rate_dl: RateEst,
    pub(crate) bucket: TokenBucket,
    pub(crate) cap_bytes: u64,
    /// Slabs this scheduler holds reserved.
    pub(crate) reserved: u64,
    pub(crate) now: Tick,
    pub(crate) wake: Tick,
    /// Retry blocked reservations when an unwanted partial ages into eviction.
    pub(crate) eviction_retry_at: Tick,
    /// Fill every peer this turn (wants, reservability or slow flags changed).
    pub(crate) dirty_all: bool,
    pub(crate) dirty: Vec<u32>,
    /// A Normal (resp. Critical) reservation failed with nothing left to evict.
    pub(crate) normal_full: bool,
    /// A slab for a piece only paused readers want was refused this turn
    /// (`reserve_slab`): skip their unreserved blocks until memory changes.
    pub(crate) paused_full: bool,
    /// Lingering readers were ended early this turn; replan at the end of it.
    pub(crate) lingering_dropped: bool,
    /// A non-urgent reservation failed while lingering readers hold freeable pieces.
    pub(crate) lingering_may_free: bool,
    /// A Normal reservation failed this turn, but a critical piece may still take a
    /// last-resort victim (`reserve_slab`); cleared once one finds none.
    pub(crate) behind_may_free: bool,
    /// A reservation failed for memory since memory was last freed (sticky across
    /// turns, unlike `normal_full`): peers may be idle for want of a victim.
    pub(crate) mem_blocked: bool,
    pub(crate) crit_full: bool,
    /// Fewest slabs a piece was refused this turn out of the emergency slabs another
    /// piece left over (`reserve_slab`); `u32::MAX` if none was.
    pub(crate) crit_short: u32,
    /// Piece using emergency slabs above the normal cap.
    pub(crate) critical_reservation: Option<usize>,
    pub(crate) eta_refresh_at: Tick,
    /// Pieces dropped so far, and pieces that got their last slab from the emergency
    /// space (lets a turn notice that depth or memory was freed mid-fill).
    pub(crate) drops: u64,
    /// Lowest eta snapshot of any peer, and the median base latency.
    pub(crate) best_eta: Option<Tick>,
    /// The two lowest eta snapshots and their peers: the slow rule's fast path.
    pub(crate) fast2: [Option<(Tick, u32)>; 2],
    /// Second-highest rate snapshot of a sampled, unchoked, unsnubbed peer (the
    /// highest when only one is sampled): the bar of the bandwidth-relative slow
    /// rule (`rel_slow`). Snapshot, like `fast2`.
    pub(crate) top_rate: f64,
    /// A sampled, unchoked, unsnubbed peer that is not rel-slow had room at the
    /// snapshot (`Peer::snap_room`). Without one the swarm is supply-limited:
    /// the critical push then spreads the head over every peer by block eta
    /// rather than judging rel-slow peers by the whole piece. Snapshot, like
    /// `top_rate`.
    pub(crate) fast_room: bool,
    /// When the snapshots were last refreshed (decay of `Reader::plan_rate`).
    pub(crate) snap_at: Tick,
    /// Peak-hold of the download rate (when, bytes/s), halving every 30 s,
    /// refreshed with the snapshots: the link rate that sizes the read-ahead
    /// gate (`SchedConfig::seek_ra_gate_secs`; only kept while that is on).
    pub(crate) dl_peak: (Tick, f64),
    /// The highest download rate seen at a snapshot (bytes/s), no decay: a
    /// floor on what the link carries (`SchedConfig::seek_ra_gate_max_rate`;
    /// only kept while that is on).
    pub(crate) link_max: f64,
    /// The last snapshot at which an unchoked, unsnubbed, sampled peer had
    /// room below its fill depth (`SchedConfig::burst_need_room`).
    pub(crate) room_at: Tick,
    /// Next head rescue pass (`rescue_head`), and whether the last one found
    /// head blocks on rel-slow peers (the duplicate budget's floor then applies).
    pub(crate) rescue_at: Tick,
    pub(crate) rescue_pending: bool,
    /// When the last peer was dropped as slow (`DropReason::Slow`; pacing).
    pub(crate) last_slow_drop: Option<Tick>,
    /// Slow drops in a row that found no new fast peer, and how many fast
    /// peers there were at the last one (turnover settling, `score.rs`).
    pub(crate) slow_unproductive: u32,
    pub(crate) fast_at_drop: usize,
    /// The engine's download limit is what holds the torrent back
    /// (`set_link_bound`): no peer is judged slow.
    pub(crate) link_bound: bool,
    pub(crate) median_lat: Tick,
    pub(crate) scratch_cands: Vec<fill::Cand>,
    pub(crate) scratch_late: Vec<(u32, BlockKey, Gen)>,
    pub(crate) scratch_rescue: Vec<dup::Rescue>,
    pub(crate) scratch_ticks: Vec<Tick>,
    /// Parole generations whose owner stopped this turn (`run_give_ups`).
    pub(crate) give_ups: Vec<parole::GiveUp>,
    /// Takeovers of parole pieces lost by a peer's origin: those it lost while
    /// connected (`Peer::parole_lost`) once it disconnects, a disconnect while
    /// it owns a generation it took over, and a generation it took over that
    /// failed. A peer that reconnects into a fresh slot (when its old one is
    /// taken) is then still barred, which `Piece::outpaced` alone would not
    /// do. A piece's entries go when it verifies, here and in every peer's
    /// `Peer::parole_lost`.
    pub(crate) parole_lost: Vec<parole::Loss>,
    #[cfg(any(test, feature = "sim"))]
    pub(crate) violation: Option<String>,
    /// Slabs over the cap that predate a cap reduction (I1 grace).
    #[cfg(any(test, feature = "sim"))]
    pub(crate) cap_grace: u64,
}

/// Record the first invariant violation detected while acting (test and sim builds).
macro_rules! violation {
    ($s:expr, $($arg:tt)*) => {{
        #[cfg(any(test, feature = "sim"))]
        {
            if $s.violation.is_none() {
                $s.violation = Some(format!($($arg)*));
            }
        }
    }};
}
pub(crate) use violation;

impl Scheduler {
    pub fn new(geom: Arc<Geometry>, cfg: SchedConfig) -> Self {
        let lay = Layout::new(&geom);
        let n = lay.num_pieces;
        let pieces = (0..n as u32)
            .map(|p| Piece::new(geom.blocks_in(PieceIdx(p))))
            .collect();
        // R3: the effective cap is at least 4 pieces.
        let cap_bytes = cfg.cap_bytes.max(4 * lay.piece_len);
        let bucket = TokenBucket::new(cfg.dup_burst_bytes as f64);
        let rate_dl = RateEst::new(cfg.torrent_rate_tau);
        Self {
            aux: AuxPool::new(lay.bpp),
            have: BitSet::new(lay.total_blocks),
            req: BitSet::new(lay.total_blocks),
            popen: BitSet::full(n),
            pver: BitSet::new(n),
            slab_res: BitSet::new(lay.total_slabs),
            resident: Vec::new(),
            partials: Vec::new(),
            peers: Vec::new(),
            readers: Vec::new(),
            rate_dl,
            bucket,
            cap_bytes,
            reserved: 0,
            now: 0,
            wake: NEVER,
            eviction_retry_at: NEVER,
            dirty_all: false,
            dirty: Vec::with_capacity(64),
            normal_full: false,
            paused_full: false,
            lingering_dropped: false,
            lingering_may_free: false,
            behind_may_free: false,
            mem_blocked: false,
            crit_full: false,
            crit_short: u32::MAX,
            critical_reservation: None,
            eta_refresh_at: 0,
            drops: 0,
            best_eta: None,
            fast2: [None, None],
            top_rate: 0.0,
            fast_room: false,
            snap_at: 0,
            dl_peak: (0, 0.0),
            link_max: 0.0,
            room_at: 0,
            rescue_at: 0,
            rescue_pending: false,
            last_slow_drop: None,
            slow_unproductive: 0,
            fast_at_drop: 0,
            link_bound: false,
            median_lat: cfg.default_lat,
            scratch_cands: Vec::with_capacity(256),
            scratch_late: Vec::with_capacity(64),
            scratch_rescue: Vec::new(),
            scratch_ticks: Vec::with_capacity(256),
            give_ups: Vec::new(),
            parole_lost: Vec::new(),
            #[cfg(any(test, feature = "sim"))]
            violation: None,
            #[cfg(any(test, feature = "sim"))]
            cap_grace: 0,
            pieces,
            lay,
            geom,
            cfg,
            stats: SchedStats::default(),
        }
    }

    pub fn geometry(&self) -> &Arc<Geometry> {
        &self.geom
    }

    pub fn config(&self) -> &SchedConfig {
        &self.cfg
    }

    /// Whether the engine's download limit is the binding constraint (the
    /// download runs near it). Replacing peers then cannot raise throughput,
    /// so turnover judges no peer slow while it is set.
    pub fn set_link_bound(&mut self, bound: bool) {
        self.link_bound = bound;
    }

    /// Release payload and peer state before sleeping. Paused readers keep their
    /// positions and the verified pieces they protect (the critical piece and the
    /// bytes just behind it, DESIGN §9), so a player that resumes finds its next
    /// bytes in memory while peers reconnect. Everything else is dropped, and piece
    /// generations survive to reject late completions. Calling it again while
    /// asleep (a paused reader closed) drops what only that reader protected.
    pub fn suspend(&mut self, now: Tick, budget: &mut dyn SlabBudget, out: &mut Vec<Command>) {
        self.disconnect_peers();
        self.readers.retain(|r| r.st == RState::Paused);
        let mut drop = self.partials.clone();
        drop.extend(
            self.resident
                .iter()
                .copied()
                .filter(|&p| !self.protected(p)),
        );
        for piece in drop {
            self.drop_piece(piece as usize, now, budget, out);
            out.push(Command::Reset {
                piece: PieceIdx(piece),
                new_generation: self.pieces[piece as usize].generation,
                strike: Default::default(),
            });
        }
        self.wake = NEVER;
        self.eviction_retry_at = NEVER;
        self.rate_dl = RateEst::new(self.cfg.torrent_rate_tau);
    }

    /// Drop the request pipelines after all connections have been closed.
    pub fn disconnect_peers(&mut self) {
        for slot in 0..self.peers.len() {
            self.remove_peer(slot);
        }
        self.eta_refresh_at = 0;
    }

    /// Process one event at time `now`, appending the resulting commands to `out`.
    ///
    /// Every call runs due timers (so a late `Tick` costs nothing extra), then the
    /// critical push, the fill of every peer whose situation changed, and the
    /// duplicate pass.
    pub fn on(
        &mut self,
        ev: Event,
        now: Tick,
        budget: &mut dyn SlabBudget,
        out: &mut Vec<Command>,
    ) {
        let now = now.max(self.now);
        self.now = now;
        // Headroom may have changed outside (other torrents), so retry admission.
        if self.critical_reservation.is_some() && budget.headroom() > 0 {
            self.critical_reservation = None;
        }
        self.normal_full = false;
        self.paused_full = false;
        self.lingering_may_free = false;
        self.behind_may_free = false;
        self.crit_full = false;
        self.crit_short = u32::MAX;
        let refreshed = self.refresh_snapshots(now);
        match ev {
            Event::PeerJoined {
                peer,
                has,
                fast,
                reqq,
                origin,
            } => {
                self.on_peer_joined(peer, has, fast, reqq, now, out);
                if let Some(p) = self.peers.get_mut(peer.0 as usize).and_then(Option::as_mut) {
                    p.origin = SocketAddr::new(origin.ip().to_canonical(), origin.port());
                }
            }
            Event::PeerReqq { peer, reqq } => self.on_peer_reqq(peer, reqq, now, out),
            Event::Have { peer, piece } => self.on_have(peer, piece, out),
            Event::HaveAll { peer } => self.on_have_all(peer, out),
            Event::Choked(peer) => self.on_choked(peer, now),
            Event::Unchoked(peer) => self.on_unchoked(peer, now),
            Event::Rejected { peer, key, refused } => self.on_rejected(peer, key, refused),
            Event::PeerLeft(peer) => self.remove_peer(peer.0 as usize),
            Event::BlockDone {
                peer,
                key,
                generation,
                dup,
            } => self.on_block(peer, key, generation, dup, now, out),
            Event::HashProgress {
                piece,
                generation,
                upto,
                verdict,
            } => self.on_hash(piece, generation, upto, verdict, now, budget, out),
            Event::ReaderOpen {
                id,
                file,
                pos,
                end,
                hints,
            } => self.on_reader_open(id, file, pos, end, hints, false, now, out),
            Event::PrebufferOpen {
                id,
                file,
                pos,
                hints,
            } => self.on_reader_open(id, file, pos, None, hints, true, now, out),
            Event::ReaderMoved { id, pos } => self.on_reader_moved(id, pos, now, out),
            Event::ReaderWaiting { id, piece } => self.on_reader_waiting(id, piece, now, out),
            Event::ReaderHints { file, hints } => self.on_reader_hints(file, hints, now, out),
            Event::PrebufferTarget { id, bytes } => self.on_prebuffer_target(id, bytes, now, out),
            Event::ReaderPaused(id) => self.on_reader_paused(id, now, out),
            Event::ReaderClosed(id) => self.on_reader_closed(id, now, out),
            Event::Evicted(piece) => self.on_evicted(piece, budget),
            Event::Sent { peer, key } => self.on_sent(peer, key),
            Event::CapChanged { bytes } => {
                let cap = bytes.max(4 * self.lay.piece_len);
                #[cfg(any(test, feature = "sim"))]
                {
                    let cap_slabs = cap / seedpipe_types::SLAB_LEN as u64;
                    self.cap_grace = self.cap_grace.max(self.reserved.saturating_sub(cap_slabs));
                }
                self.cap_bytes = cap;
                self.replan(now, out);
            }
            Event::Tick => {}
        }
        if now >= self.wake {
            self.run_timers(now, budget, out);
        }
        self.run_give_ups(now, refreshed, budget, out);
        self.schedule(now, budget, out);
        if std::mem::take(&mut self.lingering_dropped) {
            self.expire_lingering(now, out);
            self.schedule(now, budget, out);
        }
        self.wake = self.compute_wake();
    }

    /// When the engine should send `Event::Tick` next. `None` = nothing pending.
    pub fn next_wakeup(&self) -> Option<Tick> {
        (self.wake != NEVER).then_some(self.wake)
    }

    /// Whether a piece is verified and readable.
    pub fn is_verified(&self, piece: PieceIdx) -> bool {
        self.pver.get(piece.usize())
    }

    /// Current generation of a piece.
    pub fn piece_generation(&self, piece: PieceIdx) -> Option<Gen> {
        self.pieces.get(piece.usize()).map(|p| p.generation)
    }

    /// Effective memory cap in bytes.
    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// What this torrent's readers ask of the cache burst: the seconds of
    /// consumption the readahead covers for the least-covered download-bound
    /// reader, and the largest cap a player-paced reader needs for its
    /// readahead (`Reader::paced_need`). Nothing while the engine's download
    /// limit holds the torrent back. A download-bound reader asks, and the
    /// paced cap may grow, only while some peer has room (`burst_need_room`):
    /// with every peer kept at depth more readahead would not make it faster;
    /// the paced cap grows only while the download rate is also at least
    /// `burst_paced_ratio` times what the open readers consume. A reader that
    /// seeked within `burst_min_run` (`Reader::seeked_at`) does not count; a
    /// file's first open does at once.
    pub fn burst_demand(&self) -> BurstDemand {
        let now = self.now;
        let asking_now = |r: &Reader| {
            r.st == RState::Open
                && (self.cfg.burst_min_run == 0
                    || r.seeked_at
                        .is_none_or(|t| now.saturating_sub(t) >= self.cfg.burst_min_run))
        };
        // A prebuffer asks whatever the download limit: it waits on memory,
        // not on the link.
        let asked_cap = self
            .readers
            .iter()
            .filter(|r| r.prebuffer && asking_now(r))
            .map(|r| r.paced_need)
            .max()
            .unwrap_or(0);
        if self.link_bound {
            return BurstDemand {
                asked_cap,
                ..BurstDemand::NONE
            };
        }
        let room = self.cfg.burst_need_room == 0
            || now.saturating_sub(self.room_at) <= self.cfg.burst_need_room;
        let dl = self.rate_dl.get(now);
        let min_run = self.cfg.burst_min_run;
        let asking = || {
            self.readers.iter().filter(move |r| {
                r.st == RState::Open
                    && (min_run == 0
                        || r.seeked_at.is_none_or(|t| now.saturating_sub(t) >= min_run))
            })
        };
        let readahead_secs = asking()
            .filter(|r| room && r.bulk)
            .map(|r| r.readahead as f64 / r.window_rate(dl, now))
            .reduce(f64::min);
        let paced_cap = asking()
            .filter(|r| !r.prebuffer)
            .map(|r| r.paced_need)
            .max()
            .unwrap_or(0);
        let consumed: f64 = self
            .readers
            .iter()
            .filter(|r| r.st == RState::Open && !r.prebuffer)
            .map(|r| r.window_rate(dl, now))
            .sum();
        BurstDemand {
            readahead_secs,
            paced_cap,
            paced_grow: room && paced_cap > 0 && dl >= self.cfg.burst_paced_ratio * consumed,
            asked_cap,
        }
    }

    /// Slabs this scheduler holds reserved.
    pub fn reserved_slabs(&self) -> u64 {
        self.reserved
    }

    pub fn stats(&self) -> &SchedStats {
        &self.stats
    }

    /// Connected peers that advertise every piece of the torrent.
    pub fn connected_seeders(&self) -> usize {
        self.peers
            .iter()
            .flatten()
            .filter(|peer| peer.have_all || peer.has.all())
            .count()
    }

    pub fn peer_info(&self, peer: PeerSlot) -> Option<PeerInfo> {
        let p = self.peers.get(peer.0 as usize)?.as_ref()?;
        let now = self.now;
        Some(PeerInfo {
            depth: p.depth(&self.cfg, now),
            on_wire: p.live,
            on_wire_bytes: p.live_bytes,
            rate: p.rate.get(now),
            base_lat: p.base_lat,
            rtt: p.rtt,
            sampled: p.sampled(),
            slow_start: p.slow_start,
            snubbed: p.snubbed,
            choked: p.choked,
            critical_on_wire: p.crit_live,
            timeouts_no_data: p.timeouts_no_data,
        })
    }

    /// Debug: resident verified pieces as (total, behind `pos`, protected, victims).
    #[doc(hidden)]
    pub fn resident_debug(&self, pos: u64) -> (usize, usize, usize, usize) {
        let pl = self.lay.piece_len;
        let mut out = (0, 0, 0, 0);
        for &p in &self.resident {
            let pc = &self.pieces[p as usize];
            if pc.st != piece::PState::Verified {
                continue;
            }
            out.0 += 1;
            if (p as u64 + 1) * pl <= pos {
                out.1 += 1;
            }
            if self.protected(p) {
                out.2 += 1;
            } else {
                out.3 += 1;
            }
        }
        out
    }

    /// What the swarm can deliver now: the torrent's download rate, or the capacity
    /// unchoked peers have shown, whichever is higher.
    pub(crate) fn supply_rate(&self, now: Tick) -> f64 {
        let shown: f64 = self
            .peers
            .iter()
            .flatten()
            .filter(|p| !p.choked)
            .map(|p| p.cap_rate(now))
            .sum();
        self.rate_dl.get(now).max(shown)
    }

    /// Debug: where resident verified pieces sit relative to reader `id`, and the
    /// state of every missing block of its first unverified wanted piece.
    #[doc(hidden)]
    pub fn stall_debug(&self, id: ReaderId) -> String {
        use std::fmt::Write;
        let Some(r) = self.readers.iter().find(|r| r.id == id) else {
            return String::new();
        };
        let pl = self.lay.piece_len;
        let p0 = (r.pos / pl) as u32;
        let want_end = r.ranges[reader::RA].end.max(r.ranges[reader::URG].end);
        let (mut behind, mut ahead, mut beyond, mut prot, mut victims) = (0, 0, 0, 0, 0);
        for &p in &self.resident {
            if self.pieces[p as usize].st != piece::PState::Verified {
                continue;
            }
            if p < p0 {
                behind += 1;
            } else if p < want_end {
                ahead += 1;
            } else {
                beyond += 1;
            }
            if self.protected(p) {
                prot += 1;
            } else {
                victims += 1;
            }
        }
        let mut out = format!(
            "resident behind={behind} wanted={ahead} beyond={beyond} protected={prot} victims={victims} adv={:.1}MB/s supply={:.1}MB/s",
            r.adv_rate / 1e6,
            self.supply_rate(self.now) / 1e6
        );
        let first = (p0..want_end).find(|&p| self.pieces[p as usize].st != piece::PState::Verified);
        if let Some(p) = first {
            let pc = &self.pieces[p as usize];
            let _ = write!(out, " | first missing piece {p} {:?}", pc.st);
            let mut shown = 0;
            for g in self.lay.blocks_of(p as usize, pc.nblocks) {
                if self.have.get(g) {
                    continue;
                }
                let blk = g - self.lay.blocks_of(p as usize, pc.nblocks).start;
                let mut holders = Vec::new();
                for (s, pr) in self.peers.iter().enumerate() {
                    let Some(pr) = pr else { continue };
                    for e in pr.reqs.iter() {
                        if e.key.piece.0 == p && e.key.block as usize == blk {
                            holders.push(format!(
                                "s{s}:{:?}{}{} age{}ms {:.0}KB/s{}",
                                e.state,
                                if e.on_wire { "" } else { ",outbox" },
                                if e.critical { ",crit" } else { "" },
                                self.now.saturating_sub(e.sent_at) / 1000,
                                pr.cap_rate(self.now) / 1e3,
                                if pr.choked { ",choked" } else { "" },
                            ));
                        }
                    }
                }
                let _ = write!(
                    out,
                    " b{blk}[req={} {}]",
                    self.req.get(g),
                    if holders.is_empty() {
                        "nobody".to_string()
                    } else {
                        holders.join(" ")
                    }
                );
                shown += 1;
                if shown >= 6 {
                    break;
                }
            }
        }
        out
    }

    /// Pieces partly downloaded, and verified pieces in memory.
    pub fn piece_counts(&self) -> (usize, usize) {
        (self.partials.len(), self.resident.len())
    }

    /// Partial pieces as (piece, blocks received, blocks requested, slabs reserved).
    pub fn partial_detail(&self) -> Vec<(u32, u16, u16, u16)> {
        self.partials
            .iter()
            .map(|&p| {
                let pc = &self.pieces[p as usize];
                (p, pc.nrecv, pc.nreq, pc.slabs)
            })
            .collect()
    }

    pub fn reader_info(&self, id: ReaderId) -> Option<ReaderInfo> {
        let r = self.readers.iter().find(|r| r.id == id)?;
        Some(ReaderInfo {
            pos: r.pos,
            rate_play: r.rate,
            rate_sampled: r.rate_sampled,
            window: r.window,
            readahead_bytes: r.readahead,
            window_secs: r.window_secs,
            critical: r.ranges[reader::CRIT].clone(),
            urgent: r.ranges[reader::URG].clone(),
            readahead: r.ranges[reader::RA].clone(),
            paused: r.st == RState::Paused,
            lingering: matches!(r.st, RState::Lingering(_)),
            ladder: r.ladder,
        })
    }

    /// Readahead extent and watchdog stage for each reader still open.
    pub fn reader_plans(&self) -> impl Iterator<Item = (ReaderId, (u64, u8))> + '_ {
        self.readers.iter().filter_map(|r| {
            (!matches!(r.st, RState::Lingering(_))).then_some((r.id, (r.readahead, r.ladder)))
        })
    }

    /// Check every invariant of docs/DESIGN.md §13.2 (I1–I8). Test and sim builds only.
    #[cfg(any(test, feature = "sim"))]
    pub fn check_invariants(&self, budget: &dyn SlabBudget) -> Result<(), Violation> {
        self.check_all(budget)
    }

    pub(crate) fn mark_dirty(&mut self, s: usize) {
        if let Some(Some(p)) = self.peers.get_mut(s)
            && !p.dirty
        {
            p.dirty = true;
            self.dirty.push(s as u32);
        }
    }

    /// Bump a piece's generation (I6: strictly increasing).
    pub(crate) fn bump_gen(&mut self, p: usize) {
        let old = self.pieces[p].generation;
        let new = old.next();
        if new <= old {
            violation!(
                self,
                "I6: generation of piece {p} did not grow ({old:?} -> {new:?})"
            );
        }
        self.pieces[p].generation = new;
    }
}
