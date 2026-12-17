//! The scheduler's contract with the engine: events in, commands out.
//!
//! The engine (a torrent actor) turns network and HTTP activity into [`Event`]s,
//! calls [`crate::Scheduler::on`] and executes the [`Command`]s it gets back. The
//! scheduler never does I/O and never reads a clock: time arrives as `now`.

use std::net::SocketAddr;

use seedpipe_types::{
    BitSet, BlockKey, ByteRange, FileIdx, Gen, PeerSlot, PieceIdx, ReaderId, Tick, ticks,
};
use smallvec::SmallVec;

/// Hints from the container prober (MP4 moov, MKV cues, ...) for one file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaHints {
    /// Average bitrate in bytes per second, if the container says.
    pub bytes_per_sec: Option<u64>,
    /// Byte ranges (torrent coordinates) a player will read early: indexes, headers.
    pub index: SmallVec<[ByteRange; 4]>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A peer finished the handshake. `has` is its bitfield (all false if it sent none),
    /// `fast` = BEP 6 support, `reqq` = the request queue size it advertised (or 250).
    /// `origin` is who the peer is across connections, for the parole takeover
    /// bound: its listen address if we dialled it; for a peer that connected to
    /// us, its IP and the listen port it announced (BEP 10 `p`), else its IP
    /// with port 0. Unlike the ban key, an announced port counts, so that NAT
    /// neighbours do not share their lost takeovers (engine `parole_key`).
    PeerJoined {
        peer: PeerSlot,
        has: BitSet,
        fast: bool,
        reqq: u16,
        origin: SocketAddr,
    },
    /// The peer advertised its request queue size (BEP 10 `reqq`) after it
    /// joined: its pipeline never holds more requests than that.
    PeerReqq {
        peer: PeerSlot,
        reqq: u16,
    },
    Have {
        peer: PeerSlot,
        piece: PieceIdx,
    },
    /// The peer has every piece (BEP 6 HaveAll, or a complete bitfield).
    HaveAll {
        peer: PeerSlot,
    },
    Choked(PeerSlot),
    Unchoked(PeerSlot),
    /// The peer rejected a request (BEP 6) or dropped it on choke.
    Rejected {
        peer: PeerSlot,
        key: BlockKey,
        /// The peer refused it (a BEP 6 Reject message). False when the request
        /// was dropped here: unsent at a choke, or its block could not be stored.
        refused: bool,
    },
    PeerLeft(PeerSlot),
    /// A block arrived and was committed into the piece's memory of generation `generation`.
    /// `dup` is true if another copy got there first (the claim was denied).
    BlockDone {
        peer: PeerSlot,
        key: BlockKey,
        generation: Gen,
        dup: bool,
    },
    /// The hash pool hashed `piece` up to byte `upto`; `verdict` is set when complete.
    HashProgress {
        piece: PieceIdx,
        generation: Gen,
        upto: u32,
        verdict: Option<bool>,
    },
    /// An HTTP stream started reading `file` at absolute torrent offset `pos`.
    /// `end` is the absolute end (exclusive) of a closed HTTP range that stops
    /// before the end of the file (`bytes=a-b`), `None` for an open range or a
    /// whole-file request. With `SchedConfig::range_end` a seek's reader
    /// fetches nothing past it (see there for when it is ignored).
    ReaderOpen {
        id: ReaderId,
        file: FileIdx,
        pos: u64,
        end: Option<u64>,
        hints: MediaHints,
    },
    /// Like `ReaderOpen`, for a reader nobody consumes from: a prebuffer that warms
    /// a file before its player connects. Its moves are seeks, never playback-rate
    /// samples, and a player that takes over its plan (continuation) inherits its
    /// window but no consumption state.
    PrebufferOpen {
        id: ReaderId,
        file: FileIdx,
        pos: u64,
        hints: MediaHints,
    },
    /// The reader's position moved (sent on piece boundaries or discontinuities).
    ReaderMoved {
        id: ReaderId,
        pos: u64,
    },
    /// The reader is blocked waiting for `piece`.
    ReaderWaiting {
        id: ReaderId,
        piece: PieceIdx,
    },
    /// The container prober learned `hints` for `file` after its readers opened.
    /// Every reader of the file takes them; one whose playback rate is not sampled
    /// yet seeds it from `hints.bytes_per_sec`.
    ReaderHints {
        file: FileIdx,
        hints: MediaHints,
    },
    /// How many bytes from its position prebuffer `id` is asked to hold: the
    /// seconds the caller wants at the media rate. Its readahead takes up to
    /// that much of its share, and the cache burst grows toward a cap that
    /// holds it (`Reader::paced_need`). 0: no preference.
    PrebufferTarget {
        id: ReaderId,
        bytes: u64,
    },
    /// The player stopped pulling bytes (socket backpressure for a long time).
    ReaderPaused(ReaderId),
    ReaderClosed(ReaderId),
    /// The store evicted a piece on its own (cross-torrent pressure).
    Evicted(PieceIdx),
    /// Timer: the engine calls this at or after [`crate::Scheduler::next_wakeup`].
    Tick,
    /// The peer task wrote the Request for `key`, and with it every earlier Request to
    /// this peer (the request lane of the outbox is FIFO). Optional: without it the
    /// scheduler still learns from arrivals, since a block or a reject for one request
    /// proves that all earlier requests to that peer went out. Requests it believes are
    /// unsent are dropped with `Retract`, the others with `Cancel`.
    Sent {
        peer: PeerSlot,
        key: BlockKey,
    },
    /// The memory cap changed (bytes). Window sizes follow (budget rule R2).
    CapChanged {
        bytes: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Send a request. `critical` requests may use the emergency memory headroom.
    Request {
        peer: PeerSlot,
        key: BlockKey,
        generation: Gen,
        critical: bool,
    },
    /// Remove a request from the peer's unsent outbox (free: nothing went on the wire).
    Retract {
        peer: PeerSlot,
        key: BlockKey,
    },
    /// Send a BitTorrent Cancel for a request already on the wire.
    Cancel {
        peer: PeerSlot,
        key: BlockKey,
    },
    Interest {
        peer: PeerSlot,
        on: bool,
    },
    /// Hash bytes `from..to` of the piece (incrementally). `inline_finish`: the actor
    /// should finish this small tail itself instead of using the pool.
    Hash {
        piece: PieceIdx,
        generation: Gen,
        from: u32,
        to: u32,
        inline_finish: bool,
    },
    /// The piece verified: make it readable, wake waiters, announce HAVE.
    Publish {
        piece: PieceIdx,
        generation: Gen,
    },
    /// Drop the piece's memory and start over with `new_generation` (hash failure or abandon).
    /// `strike` lists peers that contributed blocks to a failed piece.
    Reset {
        piece: PieceIdx,
        new_generation: Gen,
        strike: SmallVec<[PeerSlot; 4]>,
    },
    /// Tell the store whether this verified piece may be evicted under pressure.
    MarkEvictable {
        piece: PieceIdx,
        on: bool,
    },
    /// Free this verified piece now.
    Evict(PieceIdx),
    /// Stall watchdog moved a reader up the ladder (for logs/metrics).
    Escalate {
        reader: ReaderId,
        level: u8,
    },
    /// Give up on a reader: the HTTP body ends with an error.
    Fail {
        reader: ReaderId,
        err: StreamError,
    },
    Disconnect {
        peer: PeerSlot,
        why: DropReason,
    },
    /// Ask discovery for more peers now.
    Discover(Poke),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// Unchoked for too long without sending data.
    Idle,
    /// Contributed to too many failed pieces.
    BadData,
    /// Made room: swapped for a fresh connection, or trimmed when the peer
    /// target shrank (a paused player keeps only its best peers warm, a starving
    /// reader's extra peers go when the burst ends).
    Replaced,
    /// Replaced: far slower than the best peers while a stream needed
    /// throughput (`Scheduler::drop_worst_peers`). Not a ban: the engine only
    /// redials it later than others.
    Slow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// Waited `stall_timeout` with no block of the piece (or of the reader's
    /// critical range), or `stall_hard_limit` in all.
    StallTimeout {
        holders: u32,
        peers: u32,
        cause: StallCause,
    },
}

/// Why the watchdog gave a reader up (index into the engine's metric labels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallCause {
    /// No block for `stall_timeout`, and no connected peer holds the piece.
    NoHolder = 0,
    /// No block for `stall_timeout`, though a connected peer holds the piece.
    NoProgress = 1,
    /// Blocks kept coming, but too slowly: the wait reached `stall_hard_limit`.
    HardLimit = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poke {
    /// A reader has been waiting > 3 s.
    Stall,
    /// Too few peers for the current demand.
    LowPeers,
}

/// An invariant the scheduler broke (only produced by `check_invariants`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation(pub String);

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Tunables. Defaults follow docs/DESIGN.md §8; the simulator and benchmarks tune them.
#[derive(Clone, Debug)]
pub struct SchedConfig {
    /// Bytes after the read position that are critical (rounded out to whole pieces).
    pub critical_bytes: u64,
    /// Deadline horizon for the Urgent class.
    pub urgent_horizon: Tick,
    /// Minimum playback rate assumed when computing deadlines (bytes/s).
    pub min_rate: u64,
    /// Playback rate before any sample (bytes/s): 8 Mbit/s.
    pub default_rate: u64,
    /// Readahead time target T by download/playback ratio ρ: (ρ threshold, seconds).
    pub window_t: [(f64, u64); 3],
    /// Smallest window in bytes (also at least 2 pieces).
    pub min_window: u64,
    /// Bytes kept behind each reader.
    pub keep_behind: u64,
    /// Max share of the cap for all pinned head/index ranges.
    pub pinned_share: f64,
    /// Requests kept on the wire per peer: bounds of the BDP formula, in blocks.
    pub depth_min_blocks: u32,
    pub depth_max_blocks: u32,
    /// Initial depth for a new peer (slow start doubles it per RTT).
    pub depth_start_blocks: u32,
    /// Critical push may exceed a peer's depth by this many blocks.
    pub critical_overshoot_blocks: u32,
    /// Unsampled peers get at most this many critical blocks.
    pub unknown_peer_critical: u32,
    /// Duplicate a critical/urgent block if late by max(this fraction of eta, floor).
    pub dup_late_fraction: f64,
    pub dup_late_floor: Tick,
    /// Extra copies per block (more for the first blocks after a seek).
    pub dup_max_copies: u8,
    pub dup_max_copies_after_seek: u8,
    /// Endgame: duplicate all missing blocks of a critical piece at once below this.
    pub endgame_missing_blocks: u16,
    /// Duplicate traffic budget: fraction of the trailing rate, plus a burst.
    pub dup_budget_fraction: f64,
    pub dup_burst_bytes: u64,
    /// Request timeout = clamp(k * RTT, min, max).
    pub req_timeout_rtt_mult: f64,
    pub req_timeout_min: Tick,
    pub req_timeout_max: Tick,
    /// Snubbed after this many timeouts with no data, or this long without a block.
    pub snub_timeouts: u32,
    pub snub_after: Tick,
    /// Disconnect a peer unchoked this long with no data.
    pub idle_disconnect: Tick,
    /// A peer connected this long that has choked us throughout, is snubbed or
    /// holds nothing we lack may be swapped for a fresh one (`DropReason::Replaced`).
    pub replace_after: Tick,
    /// Stall watchdog ladder (seconds waiting): widen dup, poke discovery, warn, fail.
    /// The last step (`stall_timeout`) counts from the last block of the waited
    /// piece or of the reader's critical range, not from the start of the wait.
    pub stall_ladder: [Tick; 4],
    /// A wait on one piece fails this long after it began even while blocks still
    /// arrive (never less than `stall_ladder[3]`).
    pub stall_hard_limit: Tick,
    /// Readers linger this long after close so a quick re-open (seek) inherits the plan.
    pub reader_linger: Tick,
    /// Partials no reader has wanted for this long may be abandoned to free memory.
    pub abandon_after: Tick,
    /// Hash tails at most this long inline; larger prefixes go to the pool.
    pub inline_hash_max: u32,
    /// Hash in chunks of at least this many contiguous bytes.
    pub hash_chunk_min: u32,
    /// Payload memory cap in bytes (the engine raises it to 4 pieces when smaller, R3).
    pub cap_bytes: u64,
    /// Share of the cap available to readahead windows (R2).
    pub readahead_share: f64,
    /// Share of the cap a download-bound reader's readahead extent may reach
    /// (R2b). The cache outside readahead then holds mostly pieces already
    /// read, which are evicted on demand, so while the reader is the download's
    /// only sink the `1 - readahead_share` margin buys nothing; more seconds of
    /// readahead let slow peers finish pieces before their deadlines. Windows,
    /// the urgent span, seeks and what is kept behind keep `readahead_share`.
    /// Equal to `readahead_share` gives the 0.7.0 extent.
    pub bulk_readahead_share: f64,
    /// Pinned head of a file: min(this, 2 pieces). Pinned tail: max(this, 1 piece).
    pub head_pin_bytes: u64,
    pub tail_pin_bytes: u64,
    /// Time constants of the peer rate EWMA, the playback rate EWMA and the torrent
    /// download rate (the "trailing 10 s rate" of the duplicate bucket and of rho).
    pub peer_rate_tau: Tick,
    pub play_rate_tau: Tick,
    pub torrent_rate_tau: Tick,
    /// BDP formula: depth = rate * (base_lat + pad) * mult.
    pub depth_lat_pad: Tick,
    pub depth_bdp_mult: f64,
    /// Slow start: keep doubling while the rate grew at least this much over one RTT.
    pub slow_start_growth: f64,
    /// Slow start doubles a peer's depth only if it delivered this share of
    /// the depth its requests went out under within one unqueued round trip,
    /// `base_lat` (desktop and TV: 0.75); a peer that held that many and did
    /// not, twice running, leaves slow start. Its first step only starts the
    /// count, and the rate decides only once the depth is at its ceiling. The
    /// rate estimate alone keeps "growing" for its first second whatever the
    /// peer gives, so a 350 kB/s peer went from 8 to 64 blocks, three seconds
    /// of the pieces next to the player's head. A peer is still doubled once
    /// past the last depth it drained before that shows (the 350 kB/s peer
    /// stops at 16 or 32). 0: the rate rule alone, and the first step doubles
    /// unseen.
    pub slow_start_drain: f64,
    /// RTT assumed for a peer before its first sample (timeouts, slow-start epochs).
    pub initial_rtt: Tick,
    /// Latency assumed for unsampled peers when no peer has a sample yet.
    pub default_lat: Tick,
    /// How often peer eta snapshots (used by the slow-peer rule) are refreshed.
    pub eta_refresh: Tick,
    /// Bandwidth-relative slow rule: a sampled peer whose rate times this is
    /// below the second-best peer's rate is "rel-slow" (desktop and TV: 2.0). It
    /// starts a piece only with `slow_slack` slack against the deadline, and
    /// gives way to a holder this much faster and this much sooner. `INFINITY`
    /// turns the rule off, with the peak-hold deadlines and the critical push's
    /// whole-piece eta (exactly the 0.7.0 rule).
    pub slow_ratio: f64,
    /// Deadline slack a rel-slow peer needs to start a piece (desktop and TV: 2.0).
    pub slow_slack: f64,
    /// The most of a piece the class fill's slow rule charges a peer with, in
    /// bytes (desktop and TV: 1 MiB), or the blocks one fill hands it (its
    /// depth at the snapshot) if that is more. Every holder fills the
    /// earliest open piece, so a large piece is shared: at 4 MiB the
    /// whole-piece cost (10 s for a 0.4 MB/s peer, 40 s at 16 MiB) kept most
    /// peers out of a fast stream's readahead while the fast ones were
    /// already at depth. Pieces up to this size are charged whole, as before.
    /// Only with the relative rule on (`slow_ratio` finite). 0: always the
    /// whole piece.
    pub slow_share_bytes: u64,
    /// A peer with no rate snapshot yet (just joined) is judged by the slow
    /// rule as a rel-slow peer giving the second-best peer's rate over this
    /// (desktop and TV: 8), once it holds its probe (`unknown_peer_critical`
    /// requests, which are never held back: a peer kept off every piece
    /// could not show a rate). Before, it was never held back, so each slow
    /// newcomer took its slow-start depth (8 blocks, then 16) from the
    /// earliest open piece and held the piece after the player's head for
    /// seconds, until the head rescue moved the blocks. Its requests past the
    /// probe now come from pieces due late enough for such a peer; one fast
    /// enough shows it within a round trip and is judged by its own rate. No rule
    /// while no peer has shown a rate (`top_rate` 0); 0 off.
    pub unproven_ratio: f64,
    /// Head rescue: in each bulk or waiting reader's first this many partial
    /// critical pieces, a block whose only copy sits on a rel-slow peer is moved
    /// (unsent) or raced (on the wire) to a faster holder (desktop and TV: 2;
    /// 0 turns the rescue off).
    pub head_rescue_pieces: u32,
    /// Head rescue may retract an unsent request and reissue it (desktop and TV:
    /// true); false races every rescued block with a duplicate instead.
    pub rescue_retract: bool,
    /// Turnover toward fast seeders: while a stream is throughput-bound, a peer
    /// connected at least this long (desktop 15 s, TV 25 s) may be judged slow
    /// and replaced (`DropReason::Slow`).
    pub turnover_probation: Tick,
    /// Saturated time (requests kept at depth) a peer needs before its
    /// saturated rate counts (desktop and TV: 3 s). A peer the fill starved
    /// (full cache, slow rule) is never judged on its rate.
    pub turnover_sat_min: Tick,
    /// A peer is slow below min(`turnover_fast_enough`, max(this fraction of
    /// the third-best peer's rate, min(`turnover_slow_floor`, half that
    /// rate))) (desktop and TV: 0.25). This and the floor at 0 turn turnover
    /// off.
    pub turnover_slow_frac: f64,
    /// Bytes/s below which a peer is slow if it is also under half the
    /// third-best peer's rate (desktop and TV: 256 KiB/s). The half keeps a
    /// swarm where everyone is about as slow (our link is the limit) from
    /// churning.
    pub turnover_slow_floor: u64,
    /// Bytes/s at or above which a peer is never slow (desktop 2 MiB/s, TV
    /// 1 MiB/s).
    pub turnover_fast_enough: u64,
    /// Nobody is slow for a reader that has this many seconds of its
    /// consumption verified in a row ahead of it, or half its readahead extent
    /// if that is less (desktop and TV: 10 s): a player that keeps up needs no
    /// better peers, though it still reads as fast as the download allows. 0:
    /// such a reader counts as throughput-bound too (legacy).
    pub turnover_ahead_secs: f64,
    /// Sampled, unchoked peers needed before anyone is judged slow (desktop
    /// and TV: 8).
    pub turnover_min_peers: u32,
    /// Most of the connected peers that count as slow at once (desktop and
    /// TV: 0.25).
    pub turnover_max_share: f64,
    /// At most one slow drop per this long (desktop 2 s, TV 5 s).
    pub turnover_every: Tick,
    /// A slow peer with no request live may go this soon after the last slow
    /// drop instead (desktop and TV: 1 s): the fill gives it nothing, so its
    /// drop takes nothing from the stream. At least `turnover_every` turns
    /// this off, and with it the slow verdict on peers never kept at depth
    /// (legacy: only a saturated rate is judged).
    pub turnover_idle_every: Tick,
    /// Slow peers counted in `replaceable` (desktop 4, TV 3): the connector's
    /// replacement dials past the peer cap, which this mirrors.
    pub turnover_dials: u32,
    /// Seeders' rates count this much more when ranking peers to drop
    /// (desktop and TV: 1.5).
    pub seed_bonus: f64,
    /// Seek latency on slow swarms (DESIGN §8 "Seeks on slow swarms"): a live
    /// request whose piece enters a reader's critical or urgent range while it
    /// is the block's only copy gets a lateness check (it had none as
    /// readahead), due when its peer should deliver it or at the block's
    /// deadline if that is sooner (desktop and TV: true).
    pub urgent_rearm: bool,
    /// For this long after a seek (a fresh open or a move that is not a
    /// continuation) the head rescue guards the reader's whole critical and
    /// urgent span, not only the first `head_rescue_pieces` critical pieces
    /// of a download-bound or waiting reader (desktop and TV: 3 s; 0 off).
    /// It uses the same duplicate bucket and copy limits.
    pub seek_rescue: Tick,
    /// For `seek_rescue` after a seek, the critical range reaches at least
    /// this far past the seek point, so the critical push spreads the first
    /// bytes block by block over every holder instead of the class fill
    /// handing whole pieces to single peers (desktop and TV: 4 MiB; 0 off).
    pub seek_critical_bytes: u64,
    /// A fresh reader of a file starts its urgent span from the consumption
    /// rate the file's last reader measured (`adv_own`), not the 1 MiB/s
    /// floor. Off on desktop and TV: on peers that ignore cancels the wider
    /// span queues work the next seek never reads
    /// (`sim_fifo_peers_ignore_cancel` seek p90 191 -> 254 ms on seed 1), and
    /// it gained nothing measurable on the seek benches.
    pub seek_rate_carry: bool,
    /// Honour `ReaderOpen::end` for a seek: a closed range is wanted (and
    /// urgent, up to the urgent limit) only to its end, with no readahead past
    /// it. The end is ignored for the file's first reader and for a closed
    /// range that carries a stream on (its predecessor was open-ended or its
    /// closed range ends within a piece of the new start), so a client that
    /// reads in back-to-back closed chunks keeps its readahead (desktop and
    /// TV: true).
    pub range_end: bool,
    /// The slow rule judges a peer whose rate snapshot times this is below
    /// the second-best peer's (`top_rate`) by its eta snapshot plus the bytes
    /// given to it since the snapshot, so one fill cannot hand a slower peer
    /// several pieces near their deadline (desktop and TV: 1.5; 0 off).
    /// Peers about as fast as the best keep the snapshot alone: among equals
    /// each would look worse than the others' stale snapshots.
    pub slow_eta_own: f64,
    /// Read-ahead gate after an open-range seek: a reader that started
    /// somewhere new while the file had another reader (a player's seek, not
    /// the file's first request or a prebuffer) and gave no range end wants
    /// nothing past `seek_pos + gate + ramp` for `seek_ra_hold` after the
    /// seek, where `gate` is the larger of this and `seek_ra_gate_secs` of
    /// the link rate, and `ramp` grows with what the reader has read since
    /// the seek (`seek_ra_ramp`, `seek_ra_ramp_after`). The pieces the player
    /// waits on then get the download link and the peers' queues to
    /// themselves, as a closed range's do, instead of sharing them with
    /// readahead the player may never read (TV: 4 MiB; desktop 0, off: on
    /// the desktop seek bench's slow swarm a player reading 32 MiB after each
    /// seek took 11-16% longer with it, whatever its size, hold or ramp, as
    /// slow peers start the pieces after the head late; 0 off).
    pub seek_ra_gate: u64,
    /// Seconds of the link's peak download rate the gate covers when that is
    /// more than `seek_ra_gate`: on a fast link 4 MiB is only a blink, and
    /// the gate would slow a player filling its buffer after the seek
    /// (desktop 0.25, about 10 MB at 40 MB/s, used once the gate is on; TV 0:
    /// the fixed size only).
    pub seek_ra_gate_secs: f64,
    /// Readahead bytes the gate lets past it per byte read since the seek,
    /// until the reader has read the whole gate (desktop and TV: 1.25). A
    /// steeper ramp starts the pieces past the gate sooner: 2.0 kept a player
    /// reading 32 MiB after each seek within 2% of its fill before the gate,
    /// without the cache burst (1.25: +4.8% wait), but cost the TV seek 12%
    /// (p50 785 -> 878 ms) and doubled the waste of abandoned 4 MiB reads.
    pub seek_ra_ramp: f64,
    /// The same once the reader has read the whole gate: the head is in, the
    /// player is filling its buffer (desktop and TV: 3.0).
    pub seek_ra_ramp_after: f64,
    /// The gate opens fully this long after the seek at the latest (desktop
    /// and TV: 3 s).
    pub seek_ra_hold: Tick,
    /// The gate bounds the urgent span as well as the readahead; the critical
    /// range keeps its `seek_critical_bytes` (desktop and TV: true).
    pub seek_ra_gate_urgent: bool,
    /// No gate once this torrent has downloaded faster than this (bytes/s;
    /// the highest rate seen at a snapshot, `link_max`): the gate pays where
    /// readahead and the head share a link the swarm can fill (2.4 GHz Wi-Fi,
    /// 100 Mbit Ethernet), and costs where the link is faster than the swarm,
    /// as fewer wanted pieces put more duplicates on the head (`dup_mixed`
    /// with the TV profile and no downlink limit: mean seek +4.5%). The sim's
    /// TV swarm behind a 12 MiB/s link peaks near 12 MB/s. 0: no limit (TV:
    /// 14 MB/s; desktop: gate off).
    pub seek_ra_gate_max_rate: f64,
    /// Playback start after a container probe: players open `bytes=0-`, read
    /// the index at the end of the file (MP4 `moov`, MKV Cues) and reopen
    /// near the start. A reopen within this many bytes past the start of an
    /// open or lingering first-open reader of the file, at most
    /// `start_probe_secs` after that reader started, is playback start too:
    /// a first open, not a seek (desktop and TV: 16 MiB; 0 off).
    pub start_probe_bytes: u64,
    /// See `start_probe_bytes` (desktop and TV: 10 s).
    pub start_probe_secs: Tick,
    /// A move forward over verified pieces only (a download-bound reader
    /// draining what completed behind the piece it waited on, in one
    /// throttled move) is playback, not a seek, for the read-ahead gate and
    /// `burst_min_run`: the reader keeps its first open and gets no gate
    /// (desktop and TV: true).
    pub drain_is_playback: bool,
    /// `burst_need_room` counts only a peer with room that holds a piece no
    /// one has verified just past an open reader's readahead: work a longer
    /// readahead would give it. A peer with nothing we want (an early
    /// leecher the reader has passed) sits below its depth for good and says
    /// nothing about what more cache would buy (desktop and TV: true).
    pub burst_room_ahead: bool,
    /// A download-bound reader that seeked within this long, after a run
    /// shorter than this that read less than `burst_min_run_bytes` (a seek
    /// storm), asks the cache burst for no memory: a player that seeks every
    /// few seconds never fills a bigger readahead. A file's first open, and a
    /// seek that ends a longer run, ask at once (desktop and TV: 5 s; 0 off).
    pub burst_min_run: Tick,
    /// See `burst_min_run`: a run that read this much is no seek storm
    /// either, however short (desktop and TV: 16 MiB; 0: time only).
    pub burst_min_run_bytes: u64,
    /// Readers ask the cache burst for memory only while some unchoked,
    /// unsnubbed, sampled peer had room below its fill depth at a snapshot
    /// within this long: idle capacity a longer readahead can put to work.
    /// With every peer kept at depth the swarm sets the rate and more cache
    /// only holds memory (desktop and TV: 1 s; 0 off).
    pub burst_need_room: Tick,
    /// A player-paced reader asks the cache burst for the cap that lets its
    /// readahead cover this many seconds of playback (at most its window), when
    /// the configured cap clamps it shorter and the download rate is at least
    /// `burst_paced_ratio` times what the open readers consume (desktop and
    /// TV: 20 s; 0 off).
    pub burst_paced_secs: u64,
    /// See `burst_paced_secs` (desktop and TV: 1.5).
    pub burst_paced_ratio: f64,
}

impl Default for SchedConfig {
    fn default() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            critical_bytes: MIB,
            urgent_horizon: ticks::secs(3),
            min_rate: MIB,
            default_rate: 1_000_000,
            window_t: [(3.0, 20), (1.5, 40), (0.0, 90)],
            min_window: 4 * MIB,
            keep_behind: 2 * MIB,
            pinned_share: 0.15,
            depth_min_blocks: 4,
            depth_max_blocks: 250,
            depth_start_blocks: 8,
            critical_overshoot_blocks: 8,
            unknown_peer_critical: 4,
            dup_late_fraction: 0.5,
            dup_late_floor: ticks::ms(150),
            dup_max_copies: 2,
            dup_max_copies_after_seek: 3,
            endgame_missing_blocks: 8,
            dup_budget_fraction: 0.05,
            dup_burst_bytes: MIB,
            req_timeout_rtt_mult: 4.0,
            req_timeout_min: ticks::secs(2),
            req_timeout_max: ticks::secs(15),
            snub_timeouts: 3,
            snub_after: ticks::secs(15),
            idle_disconnect: ticks::secs(60),
            replace_after: ticks::secs(60),
            stall_ladder: [
                ticks::secs(1),
                ticks::secs(3),
                ticks::secs(10),
                ticks::secs(30),
            ],
            stall_hard_limit: ticks::secs(300),
            reader_linger: ticks::secs(3),
            abandon_after: ticks::secs(5),
            inline_hash_max: 256 * 1024,
            hash_chunk_min: 256 * 1024,
            cap_bytes: 64 * MIB,
            readahead_share: 0.8,
            bulk_readahead_share: 0.95,
            head_pin_bytes: 4 * MIB,
            tail_pin_bytes: MIB,
            peer_rate_tau: ticks::secs(2),
            play_rate_tau: ticks::secs(10),
            torrent_rate_tau: ticks::secs(10),
            depth_lat_pad: ticks::ms(50),
            depth_bdp_mult: 1.5,
            slow_start_growth: 1.25,
            slow_start_drain: 0.75,
            initial_rtt: ticks::secs(1),
            default_lat: ticks::ms(100),
            eta_refresh: ticks::ms(100),
            slow_ratio: 2.0,
            slow_slack: 2.0,
            slow_share_bytes: MIB,
            unproven_ratio: 8.0,
            head_rescue_pieces: 2,
            rescue_retract: true,
            turnover_probation: ticks::secs(15),
            turnover_sat_min: ticks::secs(3),
            turnover_slow_frac: 0.25,
            turnover_slow_floor: 256 * 1024,
            turnover_fast_enough: 2 * MIB,
            turnover_ahead_secs: 10.0,
            turnover_min_peers: 8,
            turnover_max_share: 0.25,
            turnover_every: ticks::secs(2),
            turnover_idle_every: ticks::secs(1),
            turnover_dials: 4,
            seed_bonus: 1.5,
            urgent_rearm: true,
            seek_rescue: ticks::secs(3),
            seek_critical_bytes: 4 * MIB,
            seek_rate_carry: false,
            range_end: true,
            slow_eta_own: 1.5,
            seek_ra_gate: 0,
            seek_ra_gate_secs: 0.25,
            seek_ra_ramp: 1.25,
            seek_ra_ramp_after: 3.0,
            seek_ra_hold: ticks::secs(3),
            seek_ra_gate_urgent: true,
            seek_ra_gate_max_rate: 0.0,
            start_probe_bytes: 16 << 20,
            start_probe_secs: ticks::secs(10),
            drain_is_playback: true,
            burst_room_ahead: true,
            burst_min_run: ticks::secs(5),
            burst_min_run_bytes: 16 << 20,
            burst_need_room: ticks::secs(1),
            burst_paced_secs: 20,
            burst_paced_ratio: 1.5,
        }
    }
}

impl SchedConfig {
    /// `self` with the seek switches off (`urgent_rearm`, `seek_rescue`,
    /// `seek_critical_bytes`, `seek_rate_carry`, `range_end`,
    /// `slow_eta_own`, `seek_ra_gate`): the scheduler before the seek fixes.
    /// The burst gates stay: they are cache policy, and the burst as it was
    /// before them is its own switch (`without_burst_gate`).
    pub fn without_seek_fixes(self) -> Self {
        Self {
            urgent_rearm: false,
            seek_rescue: 0,
            seek_critical_bytes: 0,
            seek_rate_carry: false,
            range_end: false,
            slow_eta_own: 0.0,
            ..self.without_seek_gate()
        }
    }

    /// `self` with the read-ahead gate after open-range seeks off
    /// (`seek_ra_gate` 0): the seek handling before the gate.
    pub fn without_seek_gate(self) -> Self {
        Self {
            seek_ra_gate: 0,
            ..self
        }
    }

    /// `self` with the cache burst asked for memory by every download-bound
    /// reader, as the first version of the burst did (`burst_min_run` and
    /// `burst_need_room` 0).
    pub fn without_burst_gate(self) -> Self {
        Self {
            burst_min_run: 0,
            burst_need_room: 0,
            ..self
        }
    }

    /// The TV profile: the single source of TV scheduler values. The fill-side
    /// fast-seeder values (slow rule, head rescue) and the seek switches equal
    /// the desktop ones, but for the read-ahead gate after open-range seeks,
    /// which is on with a fixed size (`seek_ra_gate` 4 MiB,
    /// `seek_ra_gate_secs` 0: the RT-G2's open-range seeks were 1.65x its
    /// closed ones); turnover is gentler (fewer peers, slower links, less CPU
    /// for churn).
    pub fn tv() -> Self {
        Self {
            turnover_probation: ticks::secs(25),
            turnover_fast_enough: 1024 * 1024,
            turnover_every: ticks::secs(5),
            turnover_dials: 3,
            seek_ra_gate: 4 * 1024 * 1024,
            seek_ra_gate_secs: 0.0,
            seek_ra_gate_max_rate: 14e6,
            ..Self::default()
        }
    }
}

/// Counters for metrics and tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SchedStats {
    pub requests: u64,
    pub duplicates: u64,
    pub dup_bytes: u64,
    pub cancels: u64,
    pub retracts: u64,
    pub timeouts: u64,
    pub blocks_received: u64,
    pub dup_blocks_received: u64,
    pub pieces_verified: u64,
    pub pieces_failed: u64,
    pub evictions: u64,
    pub bytes_received: u64,
    /// Requests that arrived after we cancelled them.
    pub cancelled_arrived: u64,
    /// Request timeouts that led to reassignment (the old request stays open).
    pub reassigned: u64,
    pub resets: u64,
    pub bans: u64,
    /// Parole generations dropped because their owner stopped (DESIGN §7).
    pub parole_given_up: u64,
    /// Head rescue: unsent head requests on a rel-slow peer moved to a faster
    /// holder (also counted in `retracts`, never in `duplicates`).
    pub rescue_retracts: u64,
    /// Head rescue: on-wire head requests on a rel-slow peer raced by a copy
    /// on a faster holder (also counted in `duplicates`).
    pub rescue_dups: u64,
    /// Peers disconnected as slow while a stream needed throughput.
    pub slow_drops: u64,
    /// Replans that closed the read-ahead gate on a reader that was not gated
    /// (`SchedConfig::seek_ra_gate`): about one per open-range seek. A debug
    /// counter, to see that the gate fires.
    pub gated_seeks: u64,
}

/// Snapshot of one peer's scheduling state (for tests, the simulator and metrics).
#[derive(Clone, Debug, PartialEq)]
pub struct PeerInfo {
    /// Current pipeline depth in blocks.
    pub depth: u32,
    /// Live requests on the wire (not timed out, not cancelled).
    pub on_wire: u32,
    pub on_wire_bytes: u64,
    /// Rate EWMA in bytes per second.
    pub rate: f64,
    /// Minimum-filtered latency (send to arrival minus queueing).
    pub base_lat: Option<Tick>,
    /// Send-to-arrival latency EWMA.
    pub rtt: Option<Tick>,
    /// Whether the rate estimate has enough blocks behind it.
    pub sampled: bool,
    pub slow_start: bool,
    pub snubbed: bool,
    pub choked: bool,
    pub critical_on_wire: u32,
    pub timeouts_no_data: u32,
}

/// Snapshot of one reader's plan.
#[derive(Clone, Debug, PartialEq)]
pub struct ReaderInfo {
    pub pos: u64,
    /// Playback rate EWMA in bytes per second.
    pub rate_play: f64,
    /// Whether `rate_play` comes from a playback sample (not the prober's or the
    /// default seed).
    pub rate_sampled: bool,
    /// Play-rate readahead window in bytes (bounds the urgent span).
    pub window: u64,
    /// How far ahead pieces are fetched and protected, and how far a move stays a
    /// continuation (at least `window`).
    pub readahead_bytes: u64,
    /// Readahead time target T in seconds (from the rho table).
    pub window_secs: u64,
    /// Piece ranges of the Critical, Urgent and Readahead classes.
    pub critical: std::ops::Range<u32>,
    pub urgent: std::ops::Range<u32>,
    pub readahead: std::ops::Range<u32>,
    pub paused: bool,
    pub lingering: bool,
    /// Watchdog ladder level (0 = not stalled).
    pub ladder: u8,
}
