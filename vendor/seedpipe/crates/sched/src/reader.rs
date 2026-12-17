//! Readers (HTTP streams): plan, play-rate EWMA, window by the rho table, want
//! ranges by class, protected and pinned ranges, linger and seek handling (§8, §6).

use std::ops::Range;

use seedpipe_types::{ByteRange, FileIdx, PieceIdx, ReaderId, Tick, ticks};
use smallvec::SmallVec;

use crate::api::{Command, MediaHints, SchedConfig};
use crate::{NEVER, Scheduler};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RState {
    Open,
    /// The player stopped pulling: keeps its critical piece, readahead lapses.
    Paused,
    /// Closed, plan frozen until the tick, so a quick re-open inherits it.
    Lingering(Tick),
}

/// Want classes in strict scheduling order (Index is kept separately: several ranges).
pub(crate) const CRIT: usize = 0;
pub(crate) const URG: usize = 1;
pub(crate) const RA: usize = 2;

#[derive(Clone, Debug)]
pub(crate) struct Reader {
    pub id: ReaderId,
    pub file: FileIdx,
    pub span: ByteRange,
    /// End (exclusive) of what the reader will read: the end of a closed HTTP
    /// range (`ReaderOpen::end`, with `SchedConfig::range_end`), else the end
    /// of the file. Nothing past it is wanted.
    pub end: u64,
    pub hints: MediaHints,
    pub pos: u64,
    /// Playback rate EWMA, bytes/s.
    pub rate: f64,
    pub rate_sampled: bool,
    /// A prebuffer (`Event::PrebufferOpen`): nobody consumes from it, so its moves
    /// are seeks and never sample the playback or advance rate.
    pub prebuffer: bool,
    /// Position advance rate EWMA (bytes/s), sampled on every move whether or not
    /// the reader waited: how fast the player actually consumes. A reader that reads
    /// flat out never yields a playback sample, but its deadlines are this close.
    pub adv_rate: f64,
    /// `adv_rate` without the rate a fresh seek's reader is seeded with: what this
    /// reader (or the one it continues) measured itself. The urgent span is sized
    /// from it, so the seed tightens deadlines without widening urgent work; a wide
    /// urgent span right after a seek queues work that peers ignoring cancels still
    /// serve ahead of the next seek.
    pub adv_own: f64,
    adv_from: (Tick, u64),
    /// Advance rate EWMA with unclamped samples (same τ): what the reader actually
    /// consumed, bursts after a wait included. Only `adv_estimate` reads it.
    adv_bulk: f64,
    /// When the first advance sample window opened (0: none yet). The EWMAs start
    /// from zero, so `adv_estimate` corrects for that start-up bias.
    adv_start: Tick,
    /// Download-bound: sized at its consumption rate (`window_rate`). Entered at
    /// ρ ≤ the ρ table's middle threshold, left above its top one, so a ρ hovering
    /// near the entry threshold does not resize the protected range every turn.
    pub bulk: bool,
    /// Last time the reader reported waiting for data (0: never). Only a reader
    /// that waits can be download-bound: one draining cached data never waits.
    last_wait: Tick,
    pub last_move: Tick,
    /// The reader waited for data since its last move, so the advance measures the
    /// download, not the player: no play-rate sample.
    pub waited: bool,
    pub st: RState,
    /// Play-rate window: urgent span and cancel-sweep reach.
    pub window: u64,
    /// How far ahead pieces are fetched and protected: at least `window`, sized at
    /// the advance rate for a reader that reads flat out (see `window_rate`).
    pub readahead: u64,
    /// Maximum urgent span, frozen with the window while lingering.
    urgent_limit: u64,
    pub window_secs: u64,
    /// The cap in bytes at which this reader's readahead would cover
    /// `SchedConfig::burst_paced_secs` of playback, or for a prebuffer its
    /// `prebuffer_target`, at the current split of the cache (0:
    /// download-bound, not open, or off). Asked of the cache burst
    /// (`Scheduler::burst_demand`).
    pub paced_need: u64,
    /// Bytes a prebuffer is asked to hold from its position
    /// (`Event::PrebufferTarget`; 0: none asked).
    pub prebuffer_target: u64,
    /// Start of the last seek (the first 4 blocks after it get more duplicate copies).
    pub seek_pos: u64,
    /// When the reader last started somewhere new (a fresh open or a seek
    /// move; a continuation keeps its predecessor's): the seek rescue guards
    /// its urgent span for `SchedConfig::seek_rescue` after it.
    pub seek_at: Option<Tick>,
    /// The last replan widened the critical range for the seek window
    /// (`seek_critical_bytes`): a timer replans once the window ends.
    pub seek_wide: bool,
    /// Started where no other reader of its file (prebuffers aside) was
    /// open or lingering: playback starting, not a seek. A continuation keeps
    /// it, a seek move clears it. The read-ahead gate and the burst's
    /// `burst_min_run` leave such a reader alone. A reopen near the start
    /// soon after a first open (a player's container probe,
    /// `start_probe_bytes`) is one too.
    pub first_open: bool,
    /// When the reader last started somewhere new that a player waits on,
    /// other than playback start: a seek open or a seek move, not a first
    /// open, a prebuffer (re-aimed or not) or a drain of verified pieces.
    /// `burst_min_run` counts from it; a continuation keeps it. Left unset
    /// for a seek that ends a long run (`Reader::long_run`): only a seek
    /// storm holds the burst back.
    pub seeked_at: Option<Tick>,
    /// When and where the reader's run started: its open (a continuation's
    /// predecessor's) or its last seek move; a drain keeps it. A seek after
    /// a long run is no seek storm (`burst_min_run`, `burst_min_run_bytes`).
    pub run_from: (Tick, u64),
    /// The request had no end (`ReaderOpen::end` was `None`): a player's open
    /// range. A continuation keeps it. Only these are gated after a seek: a
    /// closed range already wants nothing past its end, and a chunked client
    /// (closed ranges whose end is not honoured) needs its readahead.
    pub open_ended: bool,
    /// The read-ahead gate applies (`SchedConfig::seek_ra_gate`): an
    /// open-ended reader that started with a seek, or a continuation of one.
    pub gate: bool,
    /// The last replan cut the reader's wants at the gate: a timer replans
    /// when `seek_ra_hold` ends.
    pub gated: bool,
    /// Pieces of the critical and urgent span whose live requests have had
    /// their lateness checks armed (`Scheduler::rearm_urgent`).
    pub armed: Range<u32>,
    /// Critical, Urgent, Readahead piece ranges and their frontier cursors.
    pub ranges: [Range<u32>; 3],
    pub cursors: [u32; 3],
    /// Index class: pinned head, prober ranges, generic tail (pieces) and cursors.
    pub index: SmallVec<[Range<u32>; 6]>,
    pub index_cursors: SmallVec<[u32; 6]>,
    /// Bit `k` set: `index[k]` is a prober range (fetched before the readahead).
    pub index_hinted: u8,
    /// Protected piece ranges (behind+window, pinned).
    pub prot: SmallVec<[Range<u32>; 8]>,
    /// Bytes pinned for this reader's file.
    pub pinned_bytes: u64,
    pub waiting: Option<(PieceIdx, Tick)>,
    pub ladder: u8,
    /// Last block of the waited piece or of the critical range (at least the start
    /// of the wait): the watchdog's `stall_timeout` counts from here.
    pub progress: Tick,
    /// Peak-hold of the torrent download rate while the reader is download-bound
    /// (half-life about 10 s; 0 otherwise), refreshed with the eta snapshots. The
    /// slow rule's deadlines run at least this fast (`slow_dl_secs`), so a stall
    /// that drags the advance rate down does not loosen them and let slow peers
    /// nearer the head.
    pub plan_rate: f64,
}

impl Reader {
    pub fn new(
        id: ReaderId,
        file: FileIdx,
        span: ByteRange,
        pos: u64,
        hints: MediaHints,
        now: Tick,
        cfg: &SchedConfig,
    ) -> Self {
        let rate = hints
            .bytes_per_sec
            .map_or(cfg.default_rate as f64, |b| b as f64);
        Self {
            id,
            file,
            span,
            end: span.end,
            hints,
            pos,
            rate,
            rate_sampled: false,
            prebuffer: false,
            last_move: now,
            waited: false,
            adv_rate: 0.0,
            adv_own: 0.0,
            adv_from: (0, 0),
            adv_bulk: 0.0,
            adv_start: 0,
            bulk: false,
            last_wait: 0,
            st: RState::Open,
            window: cfg.min_window,
            readahead: cfg.min_window,
            urgent_limit: cfg.min_window,
            window_secs: 0,
            paced_need: 0,
            prebuffer_target: 0,
            seek_pos: pos,
            seek_at: None,
            seek_wide: false,
            first_open: false,
            seeked_at: None,
            run_from: (now, pos),
            open_ended: true,
            gate: false,
            gated: false,
            armed: 0..0,
            ranges: [0..0, 0..0, 0..0],
            cursors: [0; 3],
            index: SmallVec::new(),
            index_cursors: SmallVec::new(),
            index_hinted: 0,
            prot: SmallVec::new(),
            pinned_bytes: 0,
            waiting: None,
            ladder: 0,
            progress: 0,
            plan_rate: 0.0,
        }
    }

    /// Open or paused: has wants.
    pub fn active(&self) -> bool {
        matches!(self.st, RState::Open | RState::Paused)
    }

    /// Open, not a prebuffer, and within `SchedConfig::seek_rescue` of its
    /// last seek.
    pub fn after_seek(&self, now: Tick, cfg: &SchedConfig) -> bool {
        self.st == RState::Open
            && !self.prebuffer
            && cfg.seek_rescue > 0
            && self
                .seek_at
                .is_some_and(|t| now < t.saturating_add(cfg.seek_rescue))
    }

    /// The offset past which the read-ahead gate lets the reader want nothing
    /// now (`SchedConfig::seek_ra_gate`), `u64::MAX` when the gate is open.
    /// `link_rate` (bytes/s) sizes the gate with `seek_ra_gate_secs`;
    /// `link_max`, the torrent's highest download rate, above
    /// `seek_ra_gate_max_rate` opens it. Before
    /// the reader has read the gate `g` past the seek point, readahead grows
    /// by `seek_ra_ramp` per byte read, after it by `seek_ra_ramp_after`.
    pub fn gate_end(&self, now: Tick, cfg: &SchedConfig, link_rate: f64, link_max: f64) -> u64 {
        if !self.gate
            || cfg.seek_ra_gate == 0
            || self.st != RState::Open
            || self.prebuffer
            || self.end < self.span.end
            || (cfg.seek_ra_gate_max_rate > 0.0 && link_max > cfg.seek_ra_gate_max_rate)
        {
            return u64::MAX;
        }
        let Some(at) = self.seek_at else {
            return u64::MAX;
        };
        if now >= at.saturating_add(cfg.seek_ra_hold) {
            return u64::MAX;
        }
        let g = cfg
            .seek_ra_gate
            .max((cfg.seek_ra_gate_secs * link_rate).max(0.0) as u64);
        let read = self.pos.saturating_sub(self.seek_pos);
        let ramp = cfg.seek_ra_ramp.max(0.0);
        let ra = if read <= g {
            read as f64 * ramp
        } else {
            g as f64 * ramp + (read - g) as f64 * cfg.seek_ra_ramp_after.max(0.0)
        };
        self.seek_pos.saturating_add(g).saturating_add(ra as u64)
    }

    /// The run this reader is on lasted `burst_min_run` or read
    /// `burst_min_run_bytes` by `now`: a seek that ends it is no seek storm,
    /// so the next run asks the burst at once.
    pub fn long_run(&self, now: Tick, cfg: &SchedConfig) -> bool {
        let (t, from) = self.run_from;
        now.saturating_sub(t) >= cfg.burst_min_run
            || (cfg.burst_min_run_bytes > 0
                && self.pos.saturating_sub(from) >= cfg.burst_min_run_bytes)
    }

    /// Open and limited by the download: it reads flat out (`bulk`), waits for
    /// data, is on the stall ladder, or waited in the last 3 s. Turnover toward
    /// fast seeders runs only while some reader is.
    pub fn throughput_bound(&self, now: Tick) -> bool {
        self.st == RState::Open
            && (self.bulk
                || self.waiting.is_some()
                || self.ladder >= 1
                || (self.last_wait != 0 && now.saturating_sub(self.last_wait) <= ticks::secs(3)))
    }

    pub fn rate_eff(&self, cfg: &SchedConfig) -> f64 {
        self.rate.max(cfg.min_rate as f64)
    }

    /// The rate deadlines are computed at: the faster of the playback estimate and
    /// the actual advance rate.
    pub fn deadline_rate(&self, cfg: &SchedConfig) -> f64 {
        self.rate_eff(cfg).max(self.adv_rate)
    }

    /// The rate the readahead extent and cache share are sized at: the playback
    /// estimate, or the consumption rate while the reader is download-bound (`bulk`).
    /// A reader that reads flat out never yields a playback sample, so its estimate
    /// stays at the 8 Mbit/s default, and a window sized at that holds nothing for
    /// some peers under partial availability. A player that is ahead of the swarm
    /// keeps its playback-sized window even while it refills a buffer: queuing further
    /// ahead would only delay its next seek behind peers that ignore cancels.
    ///
    /// The consumption estimate is capped at twice the download rate: a reader that
    /// is download-bound consumes about what arrives, and the cap keeps a burst of
    /// cached data from taking other readers' cache share (R2).
    pub fn window_rate(&self, dl: f64, now: Tick) -> f64 {
        let rate = self.rate.max(1.0);
        if self.bulk {
            rate.max(self.adv_estimate(now).min(2.0 * dl.max(1.0)))
        } else {
            rate
        }
    }

    /// Enter or leave the download-bound state from ρ = dl / consumption rate.
    pub fn update_bulk(&mut self, dl: f64, now: Tick, cfg: &SchedConfig) {
        let adv = self.adv_estimate(now);
        if adv <= self.rate.max(1.0) || dl <= 0.0 {
            self.bulk = false;
            return;
        }
        let rho = dl / adv;
        let enter = cfg.window_t.get(1).map_or(1.5, |&(thr, _)| thr);
        let leave = cfg.window_t.first().map_or(3.0, |&(thr, _)| thr);
        let waits = self.last_wait != 0 && now.saturating_sub(self.last_wait) <= ticks::secs(3);
        if rho <= enter && waits {
            self.bulk = true;
        } else if rho > leave {
            self.bulk = false;
        }
    }

    /// How fast the reader consumes, for sizing (not deadlines): the unclamped advance
    /// EWMA, corrected for starting at zero as the torrent rate meter is. The clamped
    /// `adv_rate` undercounts a reader that waits for a piece and then drains what
    /// completed behind it, and uncorrected, a fresh read looks half as fast as it is
    /// for its first few seconds. Zero for the first 300 ms, while one move decides it.
    pub fn adv_estimate(&self, now: Tick) -> f64 {
        if self.adv_start == 0 {
            return 0.0;
        }
        let elapsed = now.saturating_sub(self.adv_start);
        if elapsed < ticks::ms(300) {
            return 0.0;
        }
        let corr = 1.0 - (-(elapsed as f64) / ticks::secs(3) as f64).exp();
        self.adv_bulk / corr
    }

    /// Seconds until the player reaches `off` (0 for bytes behind it).
    pub fn deadline_secs(&self, off: u64, cfg: &SchedConfig) -> f64 {
        off.saturating_sub(self.pos) as f64 / self.deadline_rate(cfg)
    }

    /// Seconds until the player reaches `off`, as the slow rule sees it: at
    /// `plan_rate` if that is faster, so a stalled download-bound reader keeps
    /// the deadlines it had while data flowed. Only the slow rule's deadline
    /// (the fill, the critical push and I4); EDF order and the player's own
    /// deadlines keep `deadline_secs`. With the relative rule off
    /// (`slow_ratio` infinite) it is `deadline_secs`.
    pub fn slow_dl_secs(&self, off: u64, cfg: &SchedConfig) -> f64 {
        let mut rate = self.deadline_rate(cfg);
        if cfg.slow_ratio.is_finite() {
            rate = rate.max(self.plan_rate);
        }
        off.saturating_sub(self.pos) as f64 / rate
    }

    /// Advance-rate sample for a continuation move to `new_pos` (τ = 3 s). Moves
    /// closer than 100 ms are accumulated into the next sample.
    ///
    /// Samples are clamped to `limit` (what the swarm can supply): a player draining
    /// bytes already in memory advances at RAM speed for a moment, and taken at face
    /// value that would make every deadline imminent (mass duplicates, slow peers
    /// skipped) for the next few seconds.
    pub fn sample_advance(&mut self, now: Tick, new_pos: u64, limit: f64) {
        let (t0, p0) = self.adv_from;
        if t0 == 0 || new_pos < p0 {
            if self.adv_start == 0 {
                self.adv_start = now;
            }
            self.adv_from = (now, new_pos);
            return;
        }
        let dt = now.saturating_sub(t0);
        if dt < ticks::ms(100) {
            return;
        }
        let raw = (new_pos - p0) as f64 / ticks::as_secs_f64(dt);
        let sample = raw.min(limit);
        let a = 1.0 - (-(dt as f64) / ticks::secs(3) as f64).exp();
        self.adv_rate += a * (sample - self.adv_rate);
        self.adv_own += a * (sample - self.adv_own);
        // One sample spanning a long stall must not replace the estimate outright.
        let a_bulk = 1.0 - (-(dt.min(ticks::secs(1)) as f64) / ticks::secs(3) as f64).exp();
        self.adv_bulk += a_bulk * (raw - self.adv_bulk);
        self.adv_from = (now, new_pos);
    }

    pub fn wants(&self, p: u32) -> bool {
        self.ranges.iter().any(|r| r.contains(&p)) || self.index.iter().any(|r| r.contains(&p))
    }

    pub fn wants_urgent(&self, p: u32) -> bool {
        self.ranges[CRIT].contains(&p) || self.ranges[URG].contains(&p)
    }

    pub fn protects(&self, p: u32) -> bool {
        self.prot.iter().any(|r| r.contains(&p))
    }

    /// Whether this reader protects piece `p` (ending at byte `end`) only to keep it
    /// behind its position: `p` lies wholly behind `pos` and outside the pinned
    /// ranges. The position range comes first in `prot` (see `set_ranges`).
    pub fn keeps_behind_only(&self, p: u32, end: u64) -> bool {
        end <= self.pos && !self.prot.iter().skip(1).any(|r| r.contains(&p))
    }

    /// EWMA (tau = 10 s) of position advance, only while the player is the bottleneck.
    /// Use the same supply limit as the advance rate. A reader draining cached data
    /// can inflate the playback estimate and make distant pieces look urgent.
    pub fn sample_rate(&mut self, now: Tick, new_pos: u64, cfg: &SchedConfig, limit: f64) {
        let dt = now.saturating_sub(self.last_move);
        if self.waited || dt < ticks::ms(10) || new_pos <= self.pos {
            return;
        }
        let sample = ((new_pos - self.pos) as f64 / ticks::as_secs_f64(dt)).min(limit);
        if !self.rate_sampled {
            self.rate = sample;
            self.rate_sampled = true;
        } else {
            let a = 1.0 - (-(dt as f64) / cfg.play_rate_tau.max(1) as f64).exp();
            self.rate += a * (sample - self.rate);
        }
    }

    /// When the watchdog's next step is due. The earlier steps count from the
    /// start of the wait; the last one (fail) from the last progress, but no later
    /// than `stall_hard_limit` after the start.
    pub fn next_ladder_due(&self, cfg: &SchedConfig) -> Tick {
        let Some((_, since)) = self.waiting else {
            return NEVER;
        };
        let step = self.ladder as usize;
        let last = cfg.stall_ladder.len() - 1;
        match step.cmp(&last) {
            std::cmp::Ordering::Less => since + cfg.stall_ladder[step],
            std::cmp::Ordering::Equal => self.stalled_at(cfg).min(self.hard_limit_at(cfg)),
            std::cmp::Ordering::Greater => NEVER,
        }
    }

    /// `stall_timeout` after the last progress of the wait.
    pub fn stalled_at(&self, cfg: &SchedConfig) -> Tick {
        let since = self.waiting.map_or(NEVER, |(_, t)| t);
        self.progress.max(since).saturating_add(cfg.stall_ladder[3])
    }

    /// `stall_hard_limit` (at least `stall_timeout`) after the start of the wait.
    pub fn hard_limit_at(&self, cfg: &SchedConfig) -> Tick {
        let since = self.waiting.map_or(NEVER, |(_, t)| t);
        since.saturating_add(cfg.stall_hard_limit.max(cfg.stall_ladder[3]))
    }
}

/// T from the rho table: the first row whose threshold rho exceeds.
pub(crate) fn window_secs(cfg: &SchedConfig, rho: f64) -> u64 {
    for &(thr, t) in &cfg.window_t {
        if rho > thr {
            return t;
        }
    }
    cfg.window_t.last().map_or(90, |&(_, t)| t)
}

impl Scheduler {
    pub(crate) fn reader_idx(&self, id: ReaderId) -> Option<usize> {
        self.readers
            .iter()
            .position(|r| r.id == id && !matches!(r.st, RState::Lingering(_)))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn on_reader_open(
        &mut self,
        id: ReaderId,
        file: FileIdx,
        pos: u64,
        end: Option<u64>,
        hints: MediaHints,
        prebuffer: bool,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let Some(span) = self.geom.file_span(file) else {
            return;
        };
        if let Some(i) = self.readers.iter().position(|r| r.id == id) {
            self.readers.remove(i);
        }
        let pos = pos.clamp(span.start, span.end);
        let mut r = Reader::new(id, file, span, pos, hints, now, &self.cfg);
        r.prebuffer = prebuffer;
        r.open_ended = end.is_none();
        // Playback starting: no other reader of the file but prebuffers (a
        // player taking over a prebuffer's window is a continuation below).
        // A reopen near the start soon after a first open is playback start
        // after a container probe (`start_probe_bytes`).
        let probe = self.cfg.start_probe_bytes;
        r.first_open = !self.readers.iter().any(|o| o.file == file && !o.prebuffer)
            || (probe > 0
                && self.readers.iter().any(|o| {
                    o.file == file
                        && !o.prebuffer
                        && o.first_open
                        && o.seek_pos <= pos
                        && pos - o.seek_pos < probe
                        && o.seek_at
                            .is_some_and(|t| now.saturating_sub(t) <= self.cfg.start_probe_secs)
                }));
        // Continuation test: an open or lingering reader of the same file whose window
        // covers the new start hands over its plan.
        let cont = self.readers.iter().position(|o| {
            o.file == file && o.pos <= pos && pos <= o.pos + o.readahead.max(self.lay.piece_len)
        });
        // A closed range's end is honoured only for a seek: a start somewhere
        // new while the file has another (open or lingering) reader. A closed
        // range that carries a stream on is a client reading the file in
        // chunks (or probing inside a prebuffer's window), and the first
        // request for a file may be the first of such chunks: their end says
        // nothing about where the stream stops, and stopping there would
        // start every chunk cold. A carried-on stream is one whose predecessor
        // was open-ended or whose own closed range ends at (or within a piece
        // of) the new start.
        let honour_end = match cont {
            Some(i) => {
                let o = &self.readers[i];
                o.end < o.span.end && pos > o.end.saturating_add(self.lay.piece_len)
            }
            None => self.readers.iter().any(|o| o.file == file),
        };
        if self.cfg.range_end
            && honour_end
            && let Some(e) = end
        {
            r.end = e.clamp(pos, span.end);
        }
        if let Some(i) = cont {
            let o = &self.readers[i];
            r.rate = o.rate;
            r.rate_sampled = o.rate_sampled;
            r.window = o.window;
            r.readahead = o.readahead;
            r.seek_pos = o.seek_pos;
            // A player taking over a prebuffer is a first open as a fresh open
            // would be (computed above: re-aiming the prebuffer says nothing
            // about it); a continuation of a player keeps its predecessor's.
            if !o.prebuffer {
                r.first_open = o.first_open;
            }
            r.open_ended = o.open_ended;
            r.gate = o.gate && !o.prebuffer;
            r.gated = r.gate && o.gated;
            // A player taking over a prebuffer starts playback: it gets the
            // seek window as a fresh open would (the prebuffer never had one).
            (r.seek_at, r.seeked_at) = if o.prebuffer && !prebuffer {
                r.seek_pos = pos;
                (Some(now), (!r.first_open).then_some(now))
            } else {
                r.run_from = o.run_from;
                (o.seek_at, o.seeked_at)
            };
            // The same consumer: keep its consumption state, or the first replan
            // shrinks the readahead and makes what it just fetched far ahead the
            // first eviction victims. adv_from stays unset so the reconnect gap is
            // not sampled. A prebuffer consumed nothing: there is no state to keep.
            if !o.prebuffer {
                r.adv_rate = o.adv_rate;
                r.adv_own = o.adv_own;
                r.adv_bulk = o.adv_bulk;
                r.adv_start = o.adv_start;
                r.bulk = o.bulk;
                r.last_wait = o.last_wait;
                r.plan_rate = o.plan_rate;
            }
            if matches!(o.st, RState::Lingering(_)) {
                self.readers.remove(i);
            }
        } else if !prebuffer {
            // A fresh start elsewhere in the file (a player's seek opens a new
            // request): left at zero, its deadlines would run at the 1 MiB/s floor
            // or the bitrate, so a piece a few MiB ahead looks due seconds away and
            // slow peers are given the very pieces the player waits on. Start from
            // how fast the file's last reader consumed, or failing that what the
            // swarm supplies, clamped as samples are; real consumption corrects it
            // within a few seconds (τ = 3 s). Only deadlines use it: without
            // `seek_rate_carry`, `adv_own` stays at zero, so the urgent span grows
            // with measured consumption as before.
            let limit = 2.0 * self.supply_rate(now);
            let last = self
                .readers
                .iter()
                .filter(|o| o.file == file && !o.prebuffer && o.adv_rate > 0.0)
                .max_by_key(|o| o.last_move)
                .map(|o| (o.adv_rate, o.adv_own));
            // The run this seek ends: the file's most recent player.
            let long_run = self
                .readers
                .iter()
                .filter(|o| o.file == file && !o.prebuffer)
                .max_by_key(|o| o.last_move)
                .is_some_and(|o| o.long_run(now, &self.cfg));
            r.adv_rate = last
                .map_or_else(|| self.supply_rate(now), |l| l.0)
                .min(limit);
            // With `seek_rate_carry` the urgent span starts from what the last
            // reader measured, so the bytes a seek reads in its first seconds
            // are urgent work (with lateness checks) rather than readahead.
            if self.cfg.seek_rate_carry
                && let Some((_, own)) = last
            {
                r.adv_own = own.min(limit);
            }
            r.seek_at = Some(now);
            r.seeked_at = (!r.first_open && !long_run).then_some(now);
            // A player's seek with an open range: gate its readahead.
            r.gate = r.open_ended && !r.first_open;
        }
        self.readers.push(r);
        self.replan(now, out);
        if cont.is_none() {
            self.sweep_unwanted(now, out);
        }
    }

    pub(crate) fn on_reader_moved(
        &mut self,
        id: ReaderId,
        pos: u64,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let Some(i) = self.reader_idx(id) else { return };
        let limit = (2.0 * self.supply_rate(now)).max(self.cfg.min_rate as f64);
        // The end of the reader's critical range: in a small cache readahead can
        // be shorter, and a move within that range is still playback.
        let crit_end = {
            let c = &self.readers[i].ranges[CRIT];
            if c.is_empty() {
                0
            } else {
                self.lay.piece_start(c.end as usize)
            }
        };
        // A move forward over verified pieces only: the reader drained what
        // completed behind the piece it waited on (`drain_is_playback`).
        let drained = {
            let r = &self.readers[i];
            let pos = pos.clamp(r.span.start, r.span.end);
            self.cfg.drain_is_playback
                && !r.prebuffer
                && pos > r.pos
                && self
                    .lay
                    .pieces_in(r.pos, pos)
                    .all(|p| self.pver.get(p as usize))
        };
        let cfg = &self.cfg;
        let r = &mut self.readers[i];
        let pos = pos.clamp(r.span.start, r.span.end);
        r.st = RState::Open;
        // Within the readahead extent, not just the play-rate window: a download-
        // bound reader that waited on a gap drains everything completed behind it,
        // which can jump past the window. Calling that a seek would cancel its
        // readahead and restart its consumption estimate. For a player the two are
        // the same. A prebuffer's move is the caller re-aiming it, not playback: a
        // seek, so it never yields a rate sample a player would inherit.
        let continuation =
            !r.prebuffer && pos >= r.pos && pos <= (r.pos + r.readahead).max(crit_end);
        if continuation {
            r.sample_rate(now, pos, cfg, limit);
            r.sample_advance(now, pos, limit);
            // Pieces the player read through become LRU-recent and "read".
            let from = r.pos;
            r.pos = pos;
            r.last_move = now;
            // A throttled position update can arrive after the reader has already
            // reported that it is waiting for the destination piece.
            if r.waiting
                .is_none_or(|(piece, _)| self.geom.piece_at(pos) != Some(piece))
            {
                r.waited = false;
                r.waiting = None;
                r.ladder = 0;
            }
            let ps = self.lay.pieces_in(from, pos.max(from + 1));
            for p in ps {
                if let Some(pc) = self.pieces.get_mut(p as usize) {
                    pc.last_access = now;
                    pc.ever_read = true;
                }
            }
            self.clear_boosts();
            self.replan(now, out);
        } else {
            // Before the move: the run it ends.
            let long_run = r.long_run(now, cfg);
            r.pos = pos;
            r.seek_pos = pos;
            // Re-aiming a prebuffer is not a seek anyone waits on.
            r.seek_at = (!r.prebuffer).then_some(now);
            if drained {
                // Playback went on through data we had: no seek anyone waits
                // on, so no gate, and the first open and burst standing stay.
                r.gate = false;
            } else if !r.prebuffer {
                r.first_open = false;
                r.seeked_at = (!long_run).then_some(now);
                r.run_from = (now, pos);
                r.gate = r.open_ended;
            }
            r.last_move = now;
            r.adv_from = (now, pos);
            // Consumption is re-measured from the new position, as for a new reader
            // (adv_start is set here because adv_from already is).
            r.bulk = false;
            r.adv_bulk = 0.0;
            r.adv_start = now;
            r.waited = false;
            r.waiting = None;
            r.ladder = 0;
            self.clear_boosts();
            self.replan(now, out);
            self.sweep_unwanted(now, out);
        }
    }

    pub(crate) fn on_reader_waiting(
        &mut self,
        id: ReaderId,
        piece: PieceIdx,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let Some(i) = self.reader_idx(id) else { return };
        if piece.0 as usize >= self.lay.num_pieces {
            return;
        }
        let r = &self.readers[i];
        let off = self.lay.piece_start(piece.usize()).max(r.span.start);
        let verified = self.pver.get(piece.usize());
        // A wait for a verified piece behind the known position is stale (a
        // backed-up inbox delivered it after a newer move): the player has read
        // that piece. Taking it as a move would seek the reader backwards.
        if verified && off < r.pos {
            return;
        }
        if !r.ranges[CRIT].contains(&piece.0) {
            // The player is somewhere our plan does not know about: treat as a move.
            self.on_reader_moved(id, off, now, out);
        } else if off > r.pos {
            // Moves are throttled: a player that drained verified pieces ahead of the
            // position we know reports waiting before (or instead of) its move. It
            // has read every piece before this one, so move there: otherwise they
            // stay wanted ahead of it and, in a full cache, nothing can make room for
            // the piece it waits on.
            self.on_reader_moved(id, off, now, out);
        }
        // A piece that verified before this message arrived: the player is past
        // its wait, but the wait still says where it is (the move above).
        if verified {
            return;
        }
        let Some(i) = self.reader_idx(id) else { return };
        let r = &mut self.readers[i];
        let paused = r.st == RState::Paused;
        r.st = RState::Open;
        r.waited = true;
        r.last_wait = now;
        match r.waiting {
            Some((p, _)) if p == piece => {}
            _ => {
                r.waiting = Some((piece, now));
                r.ladder = 0;
                r.progress = now;
            }
        }
        if paused {
            self.replan(now, out);
        }
    }

    /// New prober hints for `file`: every reader of it (lingering ones included, so
    /// a re-open inherits them) takes the hints, and an unsampled playback rate is
    /// re-seeded from the media bitrate. Windows follow on the replan.
    pub(crate) fn on_prebuffer_target(
        &mut self,
        id: ReaderId,
        bytes: u64,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let Some(r) = self.readers.iter_mut().find(|r| r.id == id && r.prebuffer) else {
            return;
        };
        if r.prebuffer_target == bytes {
            return;
        }
        r.prebuffer_target = bytes;
        self.replan(now, out);
    }

    pub(crate) fn on_reader_hints(
        &mut self,
        file: FileIdx,
        hints: MediaHints,
        now: Tick,
        out: &mut Vec<Command>,
    ) {
        let mut changed = false;
        for r in self.readers.iter_mut().filter(|r| r.file == file) {
            if !r.rate_sampled
                && let Some(b) = hints.bytes_per_sec.filter(|&b| b > 0)
            {
                r.rate = b as f64;
            }
            r.hints = hints.clone();
            changed = true;
        }
        if changed {
            self.replan(now, out);
        }
    }

    pub(crate) fn on_reader_paused(&mut self, id: ReaderId, now: Tick, out: &mut Vec<Command>) {
        let Some(i) = self.reader_idx(id) else { return };
        let r = &mut self.readers[i];
        r.st = RState::Paused;
        r.waiting = None;
        r.ladder = 0;
        self.clear_boosts();
        self.replan(now, out);
    }

    pub(crate) fn on_reader_closed(&mut self, id: ReaderId, now: Tick, out: &mut Vec<Command>) {
        let Some(i) = self.reader_idx(id) else { return };
        let r = &mut self.readers[i];
        r.st = RState::Lingering(now + self.cfg.reader_linger);
        r.waiting = None;
        r.ladder = 0;
        // Lingering keeps the readahead in flight for a reconnect at the same place.
        // When a newer reader of the file already plays elsewhere (a seek whose new
        // request opened before the old one closed), nobody will reconnect here, and
        // the old readahead would hold the peers' request slots until the linger ends.
        let (file, from, to) = (r.file, r.pos, r.pos + r.readahead);
        let superseded = self.readers.iter().any(|o| {
            o.id != id
                && o.file == file
                && o.st == RState::Open
                && !o.prebuffer
                && (o.pos < from || o.pos > to)
        });
        self.clear_boosts();
        self.replan(now, out);
        if superseded {
            self.sweep_unwanted(now, out);
        }
    }

    /// Recompute every reader's window, want ranges and protection (R2), then sync
    /// MarkEvictable. Called whenever readers change; cheap (a few readers).
    pub(crate) fn replan(&mut self, now: Tick, out: &mut Vec<Command>) {
        // Partials wanted under the old plan were wanted until now.
        self.touch_wanted_partials(now);
        let cfg = &self.cfg;
        let lay = &self.lay;
        let pl = lay.piece_len;
        let cap = self.cap_bytes as f64;
        let dl = self.rate_dl.get(now);

        // Pinned ranges first: they come out of the budget before windows (R2).
        let pin_cap = (cfg.pinned_share * cap) as u64;
        let mut pinned_total = 0u64;
        let mut crit_total = 0u64;
        let mut rate_sum = 0f64;
        for i in 0..self.readers.len() {
            let r = &self.readers[i];
            let first_of_file = !self.readers[..i].iter().any(|o| o.file == r.file);
            let (pinned, hinted) = pinned_ranges(r, cfg, pl, pin_cap);
            let bytes: u64 = pinned.iter().map(|x| (x.end - x.start) * pl).sum();
            if first_of_file {
                pinned_total += bytes;
            }
            if r.active() {
                crit_total += (cfg.critical_bytes.div_ceil(pl) + 1) * pl;
            }
            let r = &mut self.readers[i];
            if r.st == RState::Open {
                r.update_bulk(dl, now, cfg);
                rate_sum += r.window_rate(dl, now);
            }
            r.index = pinned
                .iter()
                .map(|x| x.start as u32..x.end as u32)
                .collect();
            r.index_hinted = hinted;
            r.pinned_bytes = bytes;
        }
        let avail = (cap * cfg.readahead_share - pinned_total as f64 - crit_total as f64).max(0.0);
        // What is kept behind a reader comes out of the share R2 leaves outside
        // readahead (2 MiB of 64 MiB is well inside it), so in a small cache it does
        // not crowd out the pieces the reader needs next.
        let keep_behind = cfg
            .keep_behind
            .min(((1.0 - cfg.readahead_share).max(0.0) * cap) as u64);
        // A download-bound reader's readahead extent may grow to the bulk share
        // (R2b), but never into what is kept behind it or the piece it needs to
        // make progress with; at 32 MiB 95% of the cap plus 2 MiB behind would
        // not fit. It never shrinks below the R2 share.
        let bulk_share = cfg.bulk_readahead_share.max(cfg.readahead_share);
        let bulk_room = (cap * bulk_share).min(cap - keep_behind as f64 - pl as f64);
        let avail_bulk = (bulk_room - pinned_total as f64 - crit_total as f64).max(avail);
        let cap_pieces = self.cap_bytes / pl;
        let (link_rate, link_max) = (self.dl_peak.1, self.link_max);
        let mut gated_seeks = 0;

        for r in &mut self.readers {
            if r.st == RState::Open {
                // The window follows the measured consumption rate itself; only
                // deadlines use the 1 MB/s floor.
                let lo = (2 * pl).max(cfg.min_window) as f64;
                let rate = r.window_rate(dl, now);
                let fraction = rate / rate_sum;
                let share = (avail * fraction).max(pl as f64);
                let sized = |rate: f64, share: f64| {
                    let t = window_secs(cfg, dl / rate);
                    ((rate * t as f64).max(lo).min(share) as u64, t)
                };
                let (window, t) = sized(r.rate.max(1.0), share);
                r.window = window;
                r.window_secs = t;
                // Only the fetch range (and with it the protected range and the
                // continuation test) grows with the consumption rate. Urgent work and
                // the cancel sweep's reach keep the play-rate window: a download-bound
                // reader's long readahead must not turn urgent and spread duplicates
                // and partials across the cache. Only that extent takes the bulk
                // share (R2b).
                let ra_share = if r.bulk {
                    (avail_bulk * fraction).max(pl as f64)
                } else {
                    share
                };
                r.readahead = sized(rate, ra_share).0.max(window);
                // A prebuffer holds what it was asked for, as far as its share
                // goes: nobody consumes it, so its consumption rate says
                // nothing about how far ahead the player will want.
                if r.prebuffer {
                    r.readahead = r.readahead.max(r.prebuffer_target.min(ra_share as u64));
                }
                // In a small cache the reservations above may leave little readahead.
                // Keep the urgent minimum useful without borrowing another reader's share.
                let urgent_floor = cfg.min_window.min((cap * fraction) as u64);
                r.urgent_limit = window.max(urgent_floor);
                // The cap at which the window would hold its playback-sized
                // readahead, up to `burst_paced_secs`: what is reserved, plus
                // this reader's share of it, over the readahead share (R2).
                r.paced_need = if cfg.readahead_share <= 0.0 {
                    0
                } else if r.prebuffer {
                    // Asked outright (`BurstDemand::asked_cap`), whatever the
                    // switches for players.
                    if r.prebuffer_target == 0 {
                        0
                    } else {
                        let want = (r.prebuffer_target as f64).max(lo);
                        let reserved = (pinned_total + crit_total) as f64;
                        ((want / fraction + reserved) / cfg.readahead_share) as u64
                    }
                } else if r.bulk || cfg.burst_paced_secs == 0 {
                    0
                } else {
                    let rate = r.rate.max(1.0);
                    let want = (rate * t.min(cfg.burst_paced_secs) as f64).max(lo);
                    let reserved = (pinned_total + crit_total) as f64;
                    ((want / fraction + reserved) / cfg.readahead_share) as u64
                };
            } else {
                r.paced_need = 0;
            }
            // The position range, the pins and one more piece to make progress with
            // fit in the cap, so this reader alone never protects all of it.
            let room = cap_pieces.saturating_sub(r.pinned_bytes / pl + 1).max(1) as u32;
            // Right after a seek the critical range covers the first
            // `seek_critical_bytes` from the seek point (`seek_rescue`).
            let seek_crit = if r.after_seek(now, cfg) {
                r.seek_pos.saturating_add(cfg.seek_critical_bytes)
            } else {
                0
            };
            r.seek_wide = seek_crit > 0;
            let gate_end = r.gate_end(now, cfg, link_rate, link_max);
            let gated = gate_end != u64::MAX;
            gated_seeks += u64::from(gated && !r.gated);
            r.gated = gated;
            set_ranges(r, cfg, lay, keep_behind, room, seek_crit, gate_end);
        }
        self.stats.gated_seeks += gated_seeks;
        self.rearm_urgent(now);
        self.touch_wanted_partials(now);
        self.sync_evictable(out);
        self.dirty_all = true;
    }

    pub(crate) fn clear_boosts(&mut self) {
        let waiting: SmallVec<[u32; 8]> = self
            .readers
            .iter()
            .filter(|r| r.ladder >= 1)
            .filter_map(|r| r.waiting.map(|(p, _)| p.0))
            .collect();
        for p in self.peers.iter_mut().flatten() {
            let boost = waiting.iter().any(|&w| p.holds(w as usize));
            self.dirty_all |= boost && !p.boost;
            p.boost = boost;
        }
    }

    pub(crate) fn wanted(&self, p: u32) -> bool {
        self.readers.iter().any(|r| r.wants(p))
    }

    pub(crate) fn protected(&self, p: u32) -> bool {
        self.readers.iter().any(|r| r.protects(p))
    }

    pub(crate) fn touch_wanted_partials(&mut self, now: Tick) {
        for i in 0..self.partials.len() {
            let p = self.partials[i];
            if self.readers.iter().any(|r| r.wants(p))
                && let Some(pc) = self.pieces.get_mut(p as usize)
            {
                pc.last_wanted = now;
            }
        }
    }

    /// A block of piece `p` became requestable again: move cursors back.
    pub(crate) fn rewind(&mut self, p: u32) {
        for r in &mut self.readers {
            for k in 0..3 {
                if r.ranges[k].contains(&p) && r.cursors[k] > p {
                    r.cursors[k] = p;
                }
            }
            for (k, rg) in r.index.iter().enumerate() {
                if rg.contains(&p)
                    && let Some(c) = r.index_cursors.get_mut(k)
                    && *c > p
                {
                    *c = p;
                }
            }
        }
    }

    /// End every lingering reader now: an active reader's critical or urgent piece
    /// needs memory their protected windows hold. Their plans are gone, so a later
    /// re-open near them starts fresh. Windows are recomputed at the end of the turn.
    ///
    /// Readers stay in place (callers may hold indices): their protection is cleared
    /// and their linger set to expire now, so the end of the turn removes them.
    ///
    /// Only lingering readers whose protection alone keeps a resident verified piece
    /// from being a victim are ended; the others free nothing and keep lingering.
    pub(crate) fn drop_lingering(&mut self, now: Tick) -> bool {
        let freeable = self.lingering_freeable();
        if freeable.is_empty() {
            return false;
        }
        for r in &mut self.readers {
            if matches!(r.st, RState::Lingering(_)) && freeable.iter().any(|&p| r.protects(p)) {
                r.st = RState::Lingering(now);
                r.prot.clear();
            }
        }
        self.lingering_dropped = true;
        true
    }

    /// Resident verified pieces protected by a lingering reader and by no active one.
    pub(crate) fn lingering_freeable(&self) -> SmallVec<[u32; 8]> {
        let mut out = SmallVec::new();
        if !self
            .readers
            .iter()
            .any(|r| matches!(r.st, RState::Lingering(_)) && !r.prot.is_empty())
        {
            return out;
        }
        for &p in &self.resident {
            let pc = &self.pieces[p as usize];
            if pc.st != crate::piece::PState::Verified {
                continue;
            }
            let lingering = self
                .readers
                .iter()
                .any(|r| matches!(r.st, RState::Lingering(_)) && r.protects(p));
            let active = self.readers.iter().any(|r| r.active() && r.protects(p));
            if lingering && !active {
                out.push(p);
                if out.len() == out.inline_size() {
                    break;
                }
            }
        }
        out
    }

    /// Linger expiry: drop readers whose linger ran out.
    pub(crate) fn expire_lingering(&mut self, now: Tick, out: &mut Vec<Command>) {
        let before = self.readers.len();
        self.readers
            .retain(|r| !matches!(r.st, RState::Lingering(t) if t <= now));
        if self.readers.len() != before {
            self.replan(now, out);
            self.sweep_unwanted(now, out);
        }
    }
}

/// Head min(4 MiB, 2 pieces), prober ranges, tail max(1 MiB, 1 piece), as piece
/// ranges, truncated so the total stays under the pinned share of the cap. The
/// prober ranges (a seek index the player reads right after the head) take the
/// budget after the head's first piece and before the rest of it. Every
/// candidate skips pieces already pinned, so each piece counts once against the
/// budget. Also the mask of entries that are prober ranges.
fn pinned_ranges(
    r: &Reader,
    cfg: &SchedConfig,
    pl: u64,
    cap: u64,
) -> (SmallVec<[Range<u64>; 6]>, u8) {
    let mut out: SmallVec<[Range<u64>; 6]> = SmallVec::new();
    let mut hinted = 0u8;
    let span = r.span;
    if span.is_empty() {
        return (out, hinted);
    }
    let to_pieces = |a: u64, b: u64| -> Range<u64> {
        if b <= a {
            a / pl..a / pl
        } else {
            a / pl..(b - 1) / pl + 1
        }
    };
    let head_len = cfg.head_pin_bytes.min(2 * pl);
    let tail_len = cfg.tail_pin_bytes.max(pl);
    let head = to_pieces(span.start, (span.start + head_len).min(span.end));
    let head_first = head.start..(head.start + 1).min(head.end);
    // (pieces, a prober range)
    let mut cand: SmallVec<[(Range<u64>, bool); 8]> = SmallVec::new();
    cand.push((head_first.clone(), false));
    for x in &r.hints.index {
        let x = x.intersect(&span);
        if !x.is_empty() {
            cand.push((to_pieces(x.start, x.end), true));
        }
    }
    cand.push((head_first.end..head.end, false));
    let tail = to_pieces(span.end.saturating_sub(tail_len).max(span.start), span.end);
    cand.push((tail, false));
    let mut used = 0u64;
    'cand: for (c, hint) in cand {
        // A probe range often starts in the head, and one at the end of the file
        // overlaps the tail: count each piece once, keeping what no earlier
        // range covers.
        let mut parts: SmallVec<[Range<u64>; 8]> = SmallVec::new();
        parts.push(c);
        for o in &out {
            let mut next: SmallVec<[Range<u64>; 8]> = SmallVec::new();
            for p in parts {
                if o.start >= p.end || o.end <= p.start {
                    next.push(p);
                    continue;
                }
                for q in [p.start..o.start, o.end..p.end] {
                    if !q.is_empty() {
                        next.push(q);
                    }
                }
            }
            parts = next;
        }
        for c in parts {
            // Nothing left of it (a head of one piece has no rest): not a sign
            // that the budget ran out.
            if c.is_empty() {
                continue;
            }
            // The rest of the head joins its first piece when nothing came between.
            let join =
                !hint && out.len() == 1 && out[0].end == c.start && c.start == head_first.end;
            if !join && out.len() == out.inline_size() {
                break 'cand;
            }
            let room = cap.saturating_sub(used) / pl;
            let n = (c.end - c.start).min(room);
            if n == 0 {
                break 'cand;
            }
            used += n * pl;
            if join {
                out[0].end = c.start + n;
            } else {
                if hint {
                    hinted |= 1 << out.len();
                }
                out.push(c.start..c.start + n);
            }
        }
    }
    (out, hinted)
}

/// Want ranges (rounded out to whole pieces: a piece is only useful once verified)
/// and protected ranges from the current position and window: the position range
/// first (`keep_behind` bytes behind `pos` to the readahead end), then the pins.
/// The position range spans at most `room` pieces: keep-behind gives way first,
/// down to the current piece, then the wanted ranges end where the room does.
fn set_ranges(
    r: &mut Reader,
    cfg: &SchedConfig,
    lay: &crate::piece::Layout,
    keep_behind: u64,
    room: u32,
    seek_crit: u64,
    gate_end: u64,
) {
    let span = r.span;
    // The urgent horizon is time to deadline: use the real consumption rate, as
    // measured by this reader (not a seek's inherited seed, see `adv_own`).
    let rate = r.rate_eff(cfg).max(r.adv_own);
    let pos = r.pos;
    let prot_lo = pos.saturating_sub(keep_behind).max(span.start);
    let mut prot: SmallVec<[Range<u32>; 8]> = SmallVec::new();
    // A closed range read to its end wants nothing more (its end may sit on a
    // piece boundary: the piece at `pos` is past it).
    if span.is_empty() || pos >= span.end || (r.end < span.end && pos >= r.end) {
        r.ranges = [0..0, 0..0, 0..0];
    } else {
        // A closed range (`Reader::end`) wants nothing past its end; the
        // piece the reader is in stays wanted.
        let stop = r.end.max(pos + 1).min(span.end);
        let p0 = (pos / lay.piece_len) as u32;
        let lo = ((prot_lo / lay.piece_len) as u32).max((p0 + 1).saturating_sub(room));
        let limit = lo + room;
        let crit_end = lay
            .piece_end_for((pos + cfg.critical_bytes).max(seek_crit).min(stop))
            .min(limit)
            .max(p0 + 1);
        // Capping the urgent span keeps distant partial pieces from crowding out
        // critical work.
        let urg_bytes = (rate * ticks::as_secs_f64(cfg.urgent_horizon)) as u64;
        let mut urg_off = pos.saturating_add(urg_bytes.min(r.urgent_limit));
        if stop < span.end {
            // All of a short closed range is due soon: the client reads it
            // and leaves.
            urg_off = urg_off.max(stop.min(pos.saturating_add(r.urgent_limit)));
        }
        // The read-ahead gate after an open-range seek (`gate_end`; MAX when
        // open) bounds the readahead and, with `seek_ra_gate_urgent`, the
        // urgent span (a flat-out reader's measured rate would carry it past
        // the gate); the critical range keeps its seek span.
        let gate_stop = gate_end.max(pos + 1);
        let urg_stop = if cfg.seek_ra_gate_urgent {
            stop.min(gate_stop)
        } else {
            stop
        };
        let urg_end = lay
            .piece_end_for(urg_off.min(urg_stop))
            .min(limit)
            .max(crit_end);
        let ra_end = lay
            .piece_end_for((pos + r.readahead).min(stop).min(gate_stop))
            .min(limit)
            .max(urg_end);
        r.ranges = [p0..crit_end, crit_end..urg_end, urg_end..ra_end];
        let end = match r.st {
            RState::Open | RState::Lingering(_) => ra_end,
            RState::Paused => crit_end,
        };
        prot.push(lay.pieces_in(prot_lo, lay.piece_start(end as usize)));
        prot[0].start = prot[0].start.max(lo);
    }
    if prot.is_empty() && !span.is_empty() {
        prot.push(lay.pieces_in(prot_lo, (pos + 1).min(span.end).max(prot_lo + 1)));
    }
    for x in &r.index {
        prot.push(x.clone());
    }
    match r.st {
        RState::Open => {}
        RState::Paused => {
            r.ranges[URG] = 0..0;
            r.ranges[RA] = 0..0;
            r.index.clear();
        }
        RState::Lingering(_) => {
            r.ranges = [0..0, 0..0, 0..0];
            r.index.clear();
        }
    }
    r.prot = prot;
    r.cursors = [r.ranges[0].start, r.ranges[1].start, r.ranges[2].start];
    r.index_cursors = r.index.iter().map(|x| x.start).collect();
}
