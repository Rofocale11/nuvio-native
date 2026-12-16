//! Engine-wide accumulators for `GET /metrics`.
//!
//! Counters here are monotonic for the life of the [`crate::Engine`]: removing a
//! torrent never lowers them (per-torrent [`crate::TorrentCounters`] go away with
//! the torrent). Updates are single `Relaxed` adds; a scrape only loads them.

use std::sync::atomic::{AtomicU64, Ordering};

use seedpipe_sched::SchedStats;

/// A counter on its own 64-byte cache line. Used for the totals bumped per
/// block or frame by different tasks (actor, peer writers, readers), so they do
/// not bounce one shared line between cores.
#[derive(Debug, Default)]
#[repr(align(64))]
pub struct HotCounter(AtomicU64);

impl std::ops::Deref for HotCounter {
    type Target = AtomicU64;
    fn deref(&self) -> &AtomicU64 {
        &self.0
    }
}

/// Totals across every torrent this engine ran. Readable without an actor hop.
#[derive(Debug)]
pub struct EngineMetrics {
    /// Piece payload received from peers, before verification; duplicates excluded.
    pub downloaded_bytes: HotCounter,
    /// Piece payload uploaded to peers.
    pub uploaded_bytes: HotCounter,
    /// Blocks received that another peer had already delivered.
    pub duplicate_bytes: AtomicU64,
    pub pieces_verified: AtomicU64,
    pub hash_failures: AtomicU64,
    /// Reader waits that reached the warning threshold.
    pub stall_warnings: AtomicU64,
    /// Bytes handed to players (prebuffers have no reader, so serve nothing).
    pub stream_served_bytes: HotCounter,
    /// Streams opened, by kind ([`STREAM_KINDS`]).
    pub stream_opens: CounterVec<2>,
    /// Streams the watchdog gave up on, by cause ([`STALL_CAUSES`]).
    pub stream_failures: CounterVec<3>,
    /// Player reader open to its first byte served, once per reader.
    pub stream_first_byte: Histogram<8>,
    /// Stall ladder steps reached, by level 1..=3 ([`ESCALATION_LEVELS`]).
    pub watchdog_escalations: CounterVec<3>,
    /// Outbound peer dials, by outcome ([`DialResult`]).
    pub peer_dials: CounterVec<{ DIAL_RESULTS.len() }>,
    /// Addresses discovery handed to connectors (repeats included).
    pub peers_discovered: AtomicU64,
    /// Dials to peers remembered from earlier connections ([`KNOWN_DIAL_RESULTS`]).
    pub known_peer_dials: CounterVec<2>,
    /// Inbound connections per transport ([`TRANSPORTS`]), by outcome
    /// ([`INBOUND_RESULTS`]).
    pub inbound: [CounterVec<3>; 2],
    /// Magnet metadata lookups finished, by outcome ([`MAGNET_RESULTS`]).
    pub magnet_resolutions: CounterVec<3>,
    /// Store writes of torrent records or metadata that failed.
    pub store_write_failures: AtomicU64,
    /// Unix seconds of the last successful store write (0 = none yet).
    pub store_last_save: AtomicU64,
    /// Sleeping torrents woken up.
    pub torrent_wakes: AtomicU64,
    /// Torrent actors that panicked (each is restarted, or its torrent failed).
    pub actor_panics: AtomicU64,
    /// Peer addresses the IP blocklist refused, by [`DIRECTIONS`]:
    /// candidates and dials (repeats included), and inbound connections.
    pub blocked_peers: CounterVec<2>,
    /// Peer connections that completed an MSE/PE exchange, by
    /// [`DIRECTIONS`] (`outbound`, `inbound`).
    pub encrypted_peers: CounterVec<2>,
    /// Scheduler counters, mirrored from each actor about once a second
    /// ([`EngineMetrics::mirror_sched`]).
    pub sched: SchedTotals,
}

/// Engine-wide totals of the schedulers' [`SchedStats`].
#[derive(Debug)]
pub struct SchedTotals {
    /// Block requests sent, duplicates included.
    pub requests: AtomicU64,
    /// Requests sent for a block already requested from another peer.
    pub duplicate_requests: AtomicU64,
    pub duplicate_request_bytes: AtomicU64,
    /// Requests withdrawn, by [`CANCEL_KINDS`]: a `cancel` went on the wire, a
    /// `retract` dropped a request still queued locally.
    pub cancels: CounterVec<2>,
    /// Blocks that arrived after their request was cancelled.
    pub cancelled_arrived: AtomicU64,
    /// Blocks received, by [`BLOCK_RESULTS`].
    pub blocks_received: CounterVec<2>,
    pub request_timeouts: AtomicU64,
    /// Pieces dropped and restarted, by [`RESET_REASONS`].
    pub piece_resets: CounterVec<2>,
    /// Verified pieces evicted from memory.
    pub evictions: AtomicU64,
    /// Peers disconnected and banned for bad data.
    pub peer_bans: AtomicU64,
}

impl Default for SchedTotals {
    fn default() -> Self {
        Self {
            requests: AtomicU64::new(0),
            duplicate_requests: AtomicU64::new(0),
            duplicate_request_bytes: AtomicU64::new(0),
            cancels: CounterVec::new(&CANCEL_KINDS),
            cancelled_arrived: AtomicU64::new(0),
            blocks_received: CounterVec::new(&BLOCK_RESULTS),
            request_timeouts: AtomicU64::new(0),
            piece_resets: CounterVec::new(&RESET_REASONS),
            evictions: AtomicU64::new(0),
            peer_bans: AtomicU64::new(0),
        }
    }
}

/// `kind` label values of [`SchedTotals::cancels`].
pub const CANCEL_KINDS: [&str; 2] = ["cancel", "retract"];
/// `result` label values of [`SchedTotals::blocks_received`].
pub const BLOCK_RESULTS: [&str; 2] = ["accepted", "duplicate"];
/// `reason` label values of [`SchedTotals::piece_resets`].
pub const RESET_REASONS: [&str; 2] = ["hash_fail", "abandon"];

/// `kind` label values of [`EngineMetrics::stream_opens`].
pub const STREAM_KINDS: [&str; 2] = ["player", "prebuffer"];
pub const STREAM_PLAYER: usize = 0;
pub const STREAM_PREBUFFER: usize = 1;
/// `cause` label values of [`EngineMetrics::stream_failures`], indexed by
/// [`seedpipe_sched::StallCause`].
pub const STALL_CAUSES: [&str; 3] = ["no_holder", "no_progress", "hard_limit"];
/// `level` label values of [`EngineMetrics::watchdog_escalations`] (level - 1).
pub const ESCALATION_LEVELS: [&str; 3] = ["1", "2", "3"];
/// `result` label values of [`EngineMetrics::known_peer_dials`].
pub const KNOWN_DIAL_RESULTS: [&str; 2] = ["ok", "failed"];
/// `transport` label values of [`EngineMetrics::inbound`].
pub const TRANSPORTS: [&str; 2] = ["tcp", "utp"];
/// `result` label values of [`EngineMetrics::inbound`]. `accepted` means the
/// handshake finished and the connection was handed to the torrent; the actor
/// can still refuse it if its slots filled meanwhile (rare).
pub const INBOUND_RESULTS: [&str; 3] = ["accepted", "handshake_failed", "rejected"];
pub const INBOUND_ACCEPTED: usize = 0;
pub const INBOUND_HANDSHAKE_FAILED: usize = 1;
pub const INBOUND_REJECTED: usize = 2;
/// `direction` label values of [`EngineMetrics::blocked_peers`] and
/// [`EngineMetrics::encrypted_peers`].
pub const DIRECTIONS: [&str; 2] = ["outbound", "inbound"];
pub const OUTBOUND: usize = 0;
pub const INBOUND: usize = 1;
/// `result` label values of [`EngineMetrics::magnet_resolutions`].
pub const MAGNET_RESULTS: [&str; 3] = ["ok", "timeout", "error"];
pub const MAGNET_OK: usize = 0;
pub const MAGNET_TIMEOUT: usize = 1;
pub const MAGNET_ERROR: usize = 2;

/// `result` label values of [`EngineMetrics::peer_dials`], by [`DialResult`].
pub const DIAL_RESULTS: [&str; 8] = [
    "ok",
    "timeout",
    "refused",
    "reset",
    "unreachable",
    "handshake_failed",
    "closed_early",
    "other",
];

/// How outbound dials by origin ended ([`DialResult::outcome`]): connected,
/// timed out, refused, hung up by the peer (reset or a failed handshake), or
/// anything else.
pub const DIAL_OUTCOMES: [&str; 5] = ["ok", "timeout", "refused", "hung_up", "other"];

/// How an outbound dial ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialResult {
    Ok,
    /// The transport connect timed out.
    Timeout,
    Refused,
    Reset,
    Unreachable,
    /// Connected, but the BitTorrent handshake failed or timed out.
    HandshakeFailed,
    /// Handed to the torrent, which closed it before the dial was reported done.
    ClosedEarly,
    Other,
}

impl DialResult {
    /// Its index in [`DIAL_OUTCOMES`].
    pub fn outcome(self) -> usize {
        match self {
            DialResult::Ok => 0,
            DialResult::Timeout => 1,
            DialResult::Refused => 2,
            DialResult::Reset | DialResult::HandshakeFailed => 3,
            DialResult::Unreachable | DialResult::ClosedEarly | DialResult::Other => 4,
        }
    }
}

/// Player first-byte buckets: 0.1, 0.25, 0.5, 1, 2, 5, 10, 30 s.
pub const FIRST_BYTE_BOUNDS: [u64; 8] = [
    100_000, 250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000, 30_000_000,
];

impl Default for EngineMetrics {
    fn default() -> Self {
        Self {
            downloaded_bytes: HotCounter::default(),
            uploaded_bytes: HotCounter::default(),
            duplicate_bytes: AtomicU64::new(0),
            pieces_verified: AtomicU64::new(0),
            hash_failures: AtomicU64::new(0),
            stall_warnings: AtomicU64::new(0),
            stream_served_bytes: HotCounter::default(),
            stream_opens: CounterVec::new(&STREAM_KINDS),
            stream_failures: CounterVec::new(&STALL_CAUSES),
            stream_first_byte: Histogram::new(&FIRST_BYTE_BOUNDS),
            watchdog_escalations: CounterVec::new(&ESCALATION_LEVELS),
            peer_dials: CounterVec::new(&DIAL_RESULTS),
            peers_discovered: AtomicU64::new(0),
            known_peer_dials: CounterVec::new(&KNOWN_DIAL_RESULTS),
            inbound: [
                CounterVec::new(&INBOUND_RESULTS),
                CounterVec::new(&INBOUND_RESULTS),
            ],
            magnet_resolutions: CounterVec::new(&MAGNET_RESULTS),
            store_write_failures: AtomicU64::new(0),
            store_last_save: AtomicU64::new(0),
            torrent_wakes: AtomicU64::new(0),
            actor_panics: AtomicU64::new(0),
            blocked_peers: CounterVec::new(&DIRECTIONS),
            encrypted_peers: CounterVec::new(&DIRECTIONS),
            sched: SchedTotals::default(),
        }
    }
}

impl EngineMetrics {
    pub(crate) fn dial(&self, result: DialResult) {
        self.peer_dials.inc(result as usize);
    }

    /// Count an inbound connection; `utp` picks the transport.
    pub(crate) fn inbound(&self, utp: bool, result: usize) {
        self.inbound[usize::from(utp)].inc(result);
    }

    /// Add what a scheduler counted since `last` (its previous snapshot) to the
    /// engine totals, then remember `cur` in `last`. A scheduler only counts up,
    /// so any field below its last value means the stats started over: all of
    /// `cur` is then new.
    pub(crate) fn mirror_sched(&self, last: &mut SchedStats, cur: &SchedStats) {
        let fields = |s: &SchedStats| {
            [
                s.requests,
                s.duplicates,
                s.dup_bytes,
                s.cancels,
                s.retracts,
                s.cancelled_arrived,
                s.blocks_received,
                s.dup_blocks_received,
                s.timeouts,
                s.resets,
                s.pieces_failed,
                s.evictions,
                s.bans,
            ]
        };
        let (now, before) = (fields(cur), fields(last));
        let restarted = now.iter().zip(&before).any(|(n, b)| n < b);
        let d: [u64; 13] = std::array::from_fn(|i| {
            if restarted {
                now[i]
            } else {
                now[i] - before[i]
            }
        });
        let [
            requests,
            duplicates,
            dup_bytes,
            cancels,
            retracts,
            cancelled_arrived,
            accepted,
            duplicate_blocks,
            timeouts,
            resets,
            hash_fails,
            evictions,
            bans,
        ] = d;
        let t = &self.sched;
        let add = |counter: &AtomicU64, n: u64| {
            if n != 0 {
                counter.fetch_add(n, Ordering::Relaxed);
            }
        };
        add(&t.requests, requests);
        add(&t.duplicate_requests, duplicates);
        add(&t.duplicate_request_bytes, dup_bytes);
        t.cancels.add(0, cancels);
        t.cancels.add(1, retracts);
        add(&t.cancelled_arrived, cancelled_arrived);
        t.blocks_received.add(0, accepted);
        t.blocks_received.add(1, duplicate_blocks);
        add(&t.request_timeouts, timeouts);
        // Every hash failure resets its piece; the other resets are partial
        // pieces abandoned under memory pressure.
        t.piece_resets.add(0, hash_fails);
        t.piece_resets.add(1, resets.saturating_sub(hash_fails));
        add(&t.evictions, evictions);
        add(&t.peer_bans, bans);
        last.clone_from(cur);
    }
}

/// Counters for one label with a fixed set of values; index `i` is `labels[i]`.
#[derive(Debug)]
pub struct CounterVec<const N: usize> {
    labels: &'static [&'static str; N],
    values: [AtomicU64; N],
}

impl<const N: usize> CounterVec<N> {
    pub const fn new(labels: &'static [&'static str; N]) -> Self {
        Self {
            labels,
            values: [const { AtomicU64::new(0) }; N],
        }
    }

    /// Add one to the series for `labels[i]` (out of range: ignored).
    pub fn inc(&self, i: usize) {
        if let Some(v) = self.values.get(i) {
            v.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Add `n` to the series for `labels[i]` (out of range: ignored).
    pub fn add(&self, i: usize, n: u64) {
        if n != 0
            && let Some(v) = self.values.get(i)
        {
            v.fetch_add(n, Ordering::Relaxed);
        }
    }

    pub fn get(&self, i: usize) -> u64 {
        self.values.get(i).map_or(0, |v| v.load(Ordering::Relaxed))
    }

    /// `(label value, count)` for every series, zeros included.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.labels
            .iter()
            .zip(&self.values)
            .map(|(&label, v)| (label, v.load(Ordering::Relaxed)))
    }
}

/// A fixed-bucket histogram of durations in microseconds. `bounds` are the
/// buckets' inclusive upper bounds, ascending; larger values land in the
/// implicit `+Inf` bucket. One observation is two `Relaxed` adds.
#[derive(Debug)]
pub struct Histogram<const N: usize> {
    bounds: &'static [u64; N],
    /// Per-bucket (not cumulative) counts; `overflow` is above the last bound.
    buckets: [AtomicU64; N],
    overflow: AtomicU64,
    sum_micros: AtomicU64,
}

/// A point-in-time copy of a [`Histogram`], cumulative as Prometheus wants it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistogramSnapshot<const N: usize> {
    pub bounds_micros: &'static [u64; N],
    /// Observations at or below each bound.
    pub cumulative: [u64; N],
    /// All observations (the `+Inf` bucket).
    pub count: u64,
    pub sum_micros: u64,
}

impl<const N: usize> Histogram<N> {
    pub const fn new(bounds: &'static [u64; N]) -> Self {
        Self {
            bounds,
            buckets: [const { AtomicU64::new(0) }; N],
            overflow: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
        }
    }

    pub fn observe_micros(&self, micros: u64) {
        let bucket = self.bounds.partition_point(|&bound| bound < micros);
        self.buckets
            .get(bucket)
            .unwrap_or(&self.overflow)
            .fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
    }

    pub fn observe(&self, duration: std::time::Duration) {
        self.observe_micros(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX));
    }

    /// The count is the sum of the buckets, so `+Inf` always equals the last
    /// cumulative bucket or more, even while observations race the snapshot.
    pub fn snapshot(&self) -> HistogramSnapshot<N> {
        let mut cumulative = [0; N];
        let mut running = 0u64;
        for (slot, bucket) in cumulative.iter_mut().zip(&self.buckets) {
            running = running.saturating_add(bucket.load(Ordering::Relaxed));
            *slot = running;
        }
        HistogramSnapshot {
            bounds_micros: self.bounds,
            cumulative,
            count: running.saturating_add(self.overflow.load(Ordering::Relaxed)),
            sum_micros: self.sum_micros.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_buckets_are_inclusive_and_cumulative() {
        static BOUNDS: [u64; 3] = [10, 100, 1000];
        let h = Histogram::new(&BOUNDS);
        for v in [0, 10, 11, 100, 999, 1000, 1001, 5000] {
            h.observe_micros(v);
        }
        let s = h.snapshot();
        assert_eq!(s.cumulative, [2, 4, 6]);
        assert_eq!(s.count, 8);
        assert_eq!(s.sum_micros, 10 + 11 + 100 + 999 + 1000 + 1001 + 5000);
    }

    #[test]
    fn sched_stats_mirror_as_deltas_and_survive_a_restart() {
        let m = EngineMetrics::default();
        let mut last = SchedStats::default();
        let mut cur = SchedStats {
            requests: 10,
            duplicates: 2,
            dup_bytes: 32_768,
            cancels: 3,
            retracts: 1,
            cancelled_arrived: 1,
            blocks_received: 8,
            dup_blocks_received: 1,
            timeouts: 4,
            reassigned: 4,
            resets: 3,
            pieces_failed: 1,
            evictions: 5,
            bans: 1,
            ..SchedStats::default()
        };
        m.mirror_sched(&mut last, &cur);
        assert_eq!(last, cur);
        // Mirroring the same snapshot again adds nothing.
        m.mirror_sched(&mut last, &cur);
        cur.requests = 15;
        cur.resets = 4;
        m.mirror_sched(&mut last, &cur);
        let t = &m.sched;
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        assert_eq!(get(&t.requests), 15);
        assert_eq!(get(&t.duplicate_request_bytes), 32_768);
        assert_eq!((t.cancels.get(0), t.cancels.get(1)), (3, 1));
        assert_eq!((t.blocks_received.get(0), t.blocks_received.get(1)), (8, 1));
        assert_eq!((t.piece_resets.get(0), t.piece_resets.get(1)), (1, 3));
        assert_eq!(get(&t.evictions), 5);
        assert_eq!(get(&t.peer_bans), 1);
        // A new scheduler starts from zero: its counts are all new.
        let fresh = SchedStats {
            requests: 6,
            timeouts: 9,
            ..SchedStats::default()
        };
        m.mirror_sched(&mut last, &fresh);
        assert_eq!(get(&t.requests), 21);
        assert_eq!(get(&t.request_timeouts), 13);
        assert_eq!(get(&t.evictions), 5);
        assert_eq!(last, fresh);
    }
}
