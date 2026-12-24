//! The torrent actor (DESIGN §5): one task per torrent that owns the scheduler,
//! the piece store's actor side, the peer table and the readers. Every input is a
//! message; each batch of messages is one store turn.

use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use seedpipe_discovery::Origin;
use seedpipe_sched::{
    Command, DropReason, Event, MediaHints, Poke, SchedStats, Scheduler, StreamError,
};
use seedpipe_store::TorrentStore;
use seedpipe_types::{ByteRange, Clock, FileIdx, PeerSlot, PieceIdx, ReaderId, Tick, ticks};
use seedpipe_wire::{BoxConn, PeerConnection};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinSet,
    time::{sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    StreamHealth,
    banlist::{BanList, offender, parole_key},
    choke::{self, OPTIMISTIC_EVERY, RECHOKE_EVERY, UPLOAD_SLOTS},
    clock::MonoClock,
    hash::{self, HashDone, HashJob, HashPool},
    health,
    meta::Meta,
    outbox::{Ctl, Outbox, Req},
    peer::{self, PeerCtx, PeerEv},
    probe,
    reader::ReaderState,
    smartban::{SmartBan, Suspect},
    telemetry::{SchedulerTelemetry, TransferRates},
};

/// Bounded actor inbox (DESIGN §5): a full inbox slows peer reads (backpressure).
pub(crate) const INBOX: usize = 4096;
/// Messages handled per store turn.
const TURN_BATCH: usize = 256;
/// How often idle readers are checked for pausing.
const PAUSE_CHECK: Duration = Duration::from_secs(5);
/// How often playback health is judged (and media probed) while readers are open.
const HEALTH_EVERY: Tick = ticks::secs(1);
/// Bytes of a file's head (and of an MP4's `moov` past `mdat`) the prober reads.
pub(crate) const PROBE_HEAD: u64 = 2 << 20;
/// A prebuffer whose file a player opened elsewhere ends this much later.
const PREBUFFER_HANDOFF: Tick = ticks::secs(5);
/// How long an Auto prebuffer waits for its file's container probe before
/// it holds `DEFAULT_PREBUFFER_SECS` without a media rate.
const AUTO_PROBE_WAIT: Tick = ticks::secs(10);
/// Peers kept connected while every player is paused: the best-scoring ones
/// (holding a paused player's next piece, then by rate shown), so a resume
/// starts at speed without holding every socket.
const WARM_PEERS: usize = 8;
/// A starving reader (waiting past the discovery poke) raises the peer cap by
/// a quarter of the target (at least 4) for this long; at most one burst per
/// [`BURST_EVERY`]. When it ends, the lowest-scoring extra peers are dropped.
const BURST_FOR: Tick = ticks::secs(30);
const BURST_EVERY: Tick = ticks::secs(60);

pub(crate) enum ActorMsg {
    Peer {
        slot: PeerSlot,
        epoch: u64,
        ev: PeerEv,
    },
    PeerGone {
        slot: PeerSlot,
        epoch: u64,
    },
    NewPeer {
        conn: PeerConnection<BoxConn>,
        addr: SocketAddr,
        /// Outbound handoffs belong to the awake phase that dialed them.
        activity: Option<CancellationToken>,
    },
    Hash(HashDone),
    ReaderOpen {
        id: ReaderId,
        file: FileIdx,
        pos: u64,
        state: Arc<ReaderState>,
    },
    ReaderMoved {
        id: ReaderId,
        pos: u64,
    },
    ReaderWaiting {
        id: ReaderId,
        piece: PieceIdx,
    },
    ReaderClosed(ReaderId),
    NetworkChanged,
    /// Something happened outside (a steal by the pool, a new payload cap): just
    /// run a turn.
    Wake,
    Telemetry(oneshot::Sender<SchedulerTelemetry>),
    /// The scheduler's debug report as text, for diagnosing stalls on devices without logs.
    Debug(oneshot::Sender<String>),
    Shutdown(oneshot::Sender<()>),
    /// Panic in the actor: tests of the supervisor.
    #[cfg(any(test, feature = "test-hooks"))]
    Panic,
}

/// Counters readable without an actor hop.
#[derive(Debug, Default)]
pub struct TorrentCounters {
    /// Peer slots in use, closing peers included: what `add_peer`, the
    /// connector and the inbound gate compare with `peer_cap`.
    pub peers: AtomicUsize,
    /// The peer count the actor wants now: the target, [`WARM_PEERS`] while
    /// every player is paused, or more for a short burst while a reader starves.
    pub(crate) peer_cap: AtomicUsize,
    /// Connected peers a fresh one would replace (choking us for long, snubbed,
    /// or holding nothing we lack), while a reader plays; refreshed each second.
    /// The connector dials past the cap and the inbound gate admits past it to
    /// find their replacements.
    pub(crate) replaceable: AtomicUsize,
    /// Fresh connections that may be dialled (or accepted) past the peer cap
    /// at once to replace useless or slow peers (`EngineConfig::replace_dials`):
    /// newcomers may stay this much past the cap until the slow peers they
    /// replace are dropped, and replaced peers may hold their slots while they
    /// close.
    pub(crate) replace_dials: AtomicUsize,
    /// Connected peers that are not being disconnected.
    pub peers_open: AtomicUsize,
    pub connected_seeders: AtomicUsize,
    pub bytes_received: AtomicU64,
    /// Piece payload uploaded to peers.
    pub bytes_sent: AtomicU64,
    pub dup_bytes: AtomicU64,
    pub pieces_verified: AtomicU64,
    pub pieces_failed: AtomicU64,
    /// Reader waits that reached the warning threshold.
    pub stalls: AtomicU64,
    pub readers: AtomicUsize,
    /// Readers currently Paused (their player stopped asking for bytes).
    pub readers_paused: AtomicUsize,
    pub asleep: AtomicBool,
    /// Engine-wide totals, bumped next to the per-torrent ones.
    pub(crate) engine: Arc<crate::EngineMetrics>,
    pub(crate) dials_in_flight: AtomicUsize,
    /// Addresses in the connector's peer book: every one discovery named (DHT,
    /// trackers, PEX) and could be dialled, connected ones included. Peers that
    /// dialled us are not in it.
    pub known_peers: AtomicUsize,
    /// How this torrent's outbound dials ended, by [`DialResult`].
    pub(crate) dial_results: [AtomicU64; crate::metrics::DIAL_RESULTS.len()],
    /// The same dials by where the address came from ([`Origin`] order), and
    /// how they ended ([`crate::metrics::DIAL_OUTCOMES`]).
    pub(crate) dial_origins: [[AtomicU64; crate::metrics::DIAL_OUTCOMES.len()]; Origin::ALL.len()],
    /// Scheduler totals for this torrent, and the gauges below: mirrored by the
    /// actor about once a second and when it sleeps (zero while asleep).
    pub(crate) request_timeouts: AtomicU64,
    pub(crate) evictions: AtomicU64,
    /// Peers dropped as slow while a stream needed throughput, and head
    /// requests on slow peers moved (retracted) or raced (duplicated).
    pub(crate) dropped_slow: AtomicU64,
    pub(crate) rescue_retracts: AtomicU64,
    pub(crate) rescue_dups: AtomicU64,
    /// Connected peers unchoking us.
    pub unchoked: AtomicUsize,
    /// Block requests on the wire (not timed out or cancelled).
    pub requests_on_wire: AtomicU64,
    /// Verified pieces held in memory.
    pub pieces_resident: AtomicUsize,
    /// Pieces partly downloaded.
    pub pieces_partial: AtomicUsize,
    /// Bans for bad data (kept while asleep): whole IPs plus single listen
    /// addresses ([`BanList::len`]).
    pub banned_ips: AtomicUsize,
    /// Payload rates over the last sample, mirrored by the actor about once a
    /// second (zero while asleep), so listings need no actor hop.
    pub download_bps: AtomicU64,
    pub upload_bps: AtomicU64,
    /// What the readers ask of the cache burst (`burst::publish`): readahead
    /// milliseconds of the least-covered download-bound reader plus one (0:
    /// none), the cap a player-paced reader asks for (doubled, plus one when
    /// it may grow; 0: none), and the clock tick they were published at.
    pub(crate) burst_demand: AtomicU64,
    pub(crate) burst_paced: AtomicU64,
    /// The cap a prebuffer asks for outright (`BurstDemand::asked_cap`).
    pub(crate) burst_asked: AtomicU64,
    pub(crate) burst_demand_at: AtomicU64,
}

impl TorrentCounters {
    /// Outbound dials this torrent has in flight.
    pub fn dials_in_flight(&self) -> usize {
        self.dials_in_flight.load(Ordering::Relaxed)
    }

    /// Count a finished outbound dial to an address `origin` named, here and
    /// in the engine totals.
    pub(crate) fn dial(&self, result: crate::metrics::DialResult, origin: Origin) {
        self.dial_results[result as usize].fetch_add(1, Ordering::Relaxed);
        self.dial_origins[origin as usize][result.outcome()].fetch_add(1, Ordering::Relaxed);
        self.engine.dial(result);
    }

    /// Outbound dials by how they ended ([`crate::metrics::DIAL_RESULTS`]),
    /// since the torrent was loaded.
    pub fn dial_results(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        crate::metrics::DIAL_RESULTS
            .iter()
            .zip(&self.dial_results)
            .map(|(name, n)| (*name, n.load(Ordering::Relaxed)))
    }

    /// Outbound dials by where the address came from, for each origin that
    /// had any: how many ended each way ([`crate::metrics::DIAL_OUTCOMES`]).
    pub fn dial_origins(
        &self,
    ) -> impl Iterator<Item = (&'static str, [u64; crate::metrics::DIAL_OUTCOMES.len()])> + '_ {
        Origin::ALL
            .iter()
            .zip(&self.dial_origins)
            .map(|(origin, counts)| {
                (
                    origin.name(),
                    counts.each_ref().map(|n| n.load(Ordering::Relaxed)),
                )
            })
            .filter(|(_, counts)| counts.iter().any(|&n| n > 0))
    }
}

/// Where probing one file stands. While a step waits, the bytes it reads are
/// pinned through the file's hints (the scheduler fetches and protects them as an
/// index range); the pin goes when the probe is done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Probe {
    /// Waiting for the first `PROBE_HEAD` bytes to verify.
    Head,
    /// MP4 with `moov` after `mdat`: waiting for the bytes at this file offset.
    Tail(u64),
    Done,
}

enum Activity {
    /// A reader is playing.
    Active,
    /// No reader is playing: the torrent sleeps at this tick. A new torrent starts
    /// here too, so one added but never streamed does not hold its peers (and file
    /// descriptors) indefinitely. While every reader is paused this is the warm
    /// phase: `keep_warm` long, with the best [`WARM_PEERS`] peers.
    Quiet(Tick),
    Asleep,
}

/// The bounded dial burst for a starving reader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Burst {
    /// The burst lasts until this tick (0: none yet).
    until: Tick,
    /// No new burst before this tick.
    next: Tick,
}

impl Burst {
    /// Start a burst at `now` unless one ran too recently. True if started.
    fn start(&mut self, now: Tick) -> bool {
        if now < self.next {
            return false;
        }
        self.until = now.saturating_add(BURST_FOR);
        self.next = now.saturating_add(BURST_EVERY);
        true
    }

    fn active(&self, now: Tick) -> bool {
        now < self.until
    }

    /// Peers the burst adds to `target`.
    fn extra(target: usize) -> usize {
        (target / 4).max(4)
    }
}

struct PeerEntry {
    epoch: u64,
    addr: SocketAddr,
    outbox: Arc<Outbox>,
    unchoked: Arc<AtomicBool>,
    interested: bool,
    cancel: CancellationToken,
    /// The scheduler dropped this peer (Disconnect) and was told PeerLeft; the task
    /// is stopping. Blocks it already committed still reach the scheduler, and the
    /// slot is not reused until the task reports PeerGone.
    closing: bool,
    /// The peer speaks BEP 6 (learned when it joins).
    fast: bool,
    /// We dialed it; only these are reported back to the connector.
    outbound: bool,
    /// Payload it sent us since the last rechoke.
    received: u64,
    /// What the connector hears when it closes (outbound peers only).
    note: CloseNote,
}

/// What the connector learns about a connection it made when it ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CloseNote {
    /// Nothing worth remembering.
    #[default]
    Plain,
    /// Dropped as slow ([`DropReason::Slow`]): redial it much later.
    Slow,
    /// Last seen holding every piece (`seed`) or among the fastest (`fast`):
    /// dial it first next time.
    Good { seed: bool, fast: bool },
}

pub(crate) struct Actor {
    pub meta: Arc<Meta>,
    pub sched: Scheduler,
    pub store: TorrentStore,
    pub clock: Arc<MonoClock>,
    pub hash: HashPool,
    pub tx: mpsc::Sender<ActorMsg>,
    pub counters: Arc<TorrentCounters>,
    pub peer_target: usize,
    pub banned: Arc<std::sync::Mutex<BanList>>,
    pub poke: Arc<Notify>,
    pub cancel: CancellationToken,
    /// Readers idle this long (in clock ticks) are reported Paused.
    pub pause_after: Tick,
    pub sleep_after: Tick,
    /// How long a torrent whose readers are all paused stays warm before it sleeps.
    pub keep_warm: Tick,
    /// Tells the connector an address is free again (peer gone or refused), so it
    /// can redial it with backoff.
    pub closed: Option<mpsc::Sender<(SocketAddr, CloseNote)>>,
    /// The engine's cap on queued upload payload, shared by every peer.
    pub uploads: Arc<crate::outbox::UploadBudget>,
    /// The torrent's swarm view for PEX and metadata, shared by its peers.
    pub swarm: Arc<crate::ext::Swarm>,
    /// The engine's transfer rate limits, shared by every peer.
    pub limits: Arc<crate::rate::RateLimits>,
    /// Which run of this torrent's actor this is (0 first; the supervisor counts
    /// restarts). Hash results and peer events of an earlier run are ignored.
    incarnation: u32,
    connection_activity: watch::Sender<Option<CancellationToken>>,
    network_changes: watch::Receiver<()>,
    activity: Activity,
    burst: Burst,
    /// When the next periodic rechoke and optimistic rotation are due.
    next_rechoke: Tick,
    next_optimistic: Tick,
    /// The optimistic upload slot's peer (by epoch), and the slot it was last
    /// given to (the rotation's cursor).
    optimistic: Option<u64>,
    optimistic_at: usize,
    smart: SmartBan,
    last_stats: Tick,
    last_bytes: u64,
    /// The scheduler stats last added to the engine totals.
    sched_mirrored: SchedStats,
    rates: TransferRates,
    peers: Vec<Option<PeerEntry>>,
    next_epoch: u64,
    readers: HashMap<ReaderId, Arc<ReaderState>>,
    /// Container probing per file (at most once per file while the actor lives),
    /// and the hints it produced, which readers opened later start with.
    probes: HashMap<FileIdx, Probe>,
    hints: HashMap<FileIdx, MediaHints>,
    last_health: Tick,
    /// The pool's payload cap the scheduler last heard. Read from the pool every
    /// turn, so a change is never lost to a full inbox (CORE-16).
    pool_cap: u64,
    /// Download rate smoothed over the 1 s samples, for the health verdicts.
    dl_smooth: health::Smoothed,
    backlog: VecDeque<HashJob>,
    local: VecDeque<Event>,
    cmds: Vec<Command>,
    tasks: JoinSet<()>,
}

impl Actor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        meta: Arc<Meta>,
        sched: Scheduler,
        store: TorrentStore,
        clock: Arc<MonoClock>,
        hash: HashPool,
        tx: mpsc::Sender<ActorMsg>,
        counters: Arc<TorrentCounters>,
        peer_target: usize,
        banned: Arc<std::sync::Mutex<BanList>>,
        poke: Arc<Notify>,
        cancel: CancellationToken,
        connection_activity: watch::Sender<Option<CancellationToken>>,
        network_changes: watch::Receiver<()>,
    ) -> Self {
        let rates = TransferRates::new(clock.as_ref());
        let swarm = crate::ext::Swarm::detached(meta.clone());
        let pool_cap = store.pool().cap_bytes();
        Self {
            meta,
            sched,
            store,
            clock,
            hash,
            tx,
            counters,
            peer_target,
            banned,
            poke,
            cancel,
            pause_after: seedpipe_types::ticks::secs(30),
            sleep_after: seedpipe_types::ticks::secs(3),
            keep_warm: seedpipe_types::ticks::secs(300),
            closed: None,
            uploads: crate::outbox::UploadBudget::new(0),
            swarm,
            limits: Arc::new(crate::rate::RateLimits::new(0, 0)),
            incarnation: 0,
            connection_activity,
            network_changes,
            activity: Activity::Quiet(Tick::MAX),
            burst: Burst::default(),
            next_rechoke: 0,
            next_optimistic: 0,
            optimistic: None,
            optimistic_at: usize::MAX,
            smart: SmartBan::new(),
            last_stats: 0,
            last_bytes: 0,
            sched_mirrored: SchedStats::default(),
            rates,
            peers: Vec::new(),
            next_epoch: 0,
            readers: HashMap::new(),
            probes: HashMap::new(),
            hints: HashMap::new(),
            last_health: 0,
            pool_cap,
            dl_smooth: health::Smoothed::default(),
            backlog: VecDeque::new(),
            local: VecDeque::new(),
            cmds: Vec::with_capacity(256),
            tasks: JoinSet::new(),
        }
    }

    /// Start as run `n` of the torrent's actor: peer epochs continue past any an
    /// earlier run handed out, so its peers' late events cannot match new ones.
    pub fn set_incarnation(&mut self, n: u32) {
        self.incarnation = n;
        self.next_epoch = u64::from(n) << 40;
    }

    /// Handle messages until stopped. The inbox is borrowed so that it outlives a
    /// panic: the supervisor starts the next run on it.
    pub async fn run(mut self, rx: &mut mpsc::Receiver<ActorMsg>) {
        let mut done: Option<oneshot::Sender<()>> = None;
        self.activity = Activity::Quiet(self.clock.now().saturating_add(self.sleep_after));
        loop {
            let mut wake = if matches!(self.activity, Activity::Asleep) {
                None
            } else {
                self.sched.next_wakeup()
            };
            if let Activity::Quiet(at) = self.activity {
                wake = Some(wake.map_or(at, |other| other.min(at)));
            }
            // The burst's end trims the extra peers.
            if matches!(self.activity, Activity::Active) && self.burst.active(self.clock.now()) {
                let at = self.burst.until;
                wake = Some(wake.map_or(at, |other| other.min(at)));
            }
            if !matches!(self.activity, Activity::Asleep)
                && self.peers.iter().flatten().any(|e| e.interested)
            {
                let at = self.next_rechoke;
                wake = Some(wake.map_or(at, |other| other.min(at)));
            }
            let mut wake = wake.map(|t| self.clock.instant(t));
            // Readers go idle without telling the actor; look again every few seconds.
            if self
                .readers
                .values()
                .any(|r| !r.paused.load(Ordering::Acquire))
            {
                let every = PAUSE_CHECK
                    .min(Duration::from_micros(self.pause_after.max(1)))
                    .min(Duration::from_micros(HEALTH_EVERY));
                let check = tokio::time::Instant::now() + every;
                wake = Some(wake.map_or(check, |w| w.min(check)));
            }
            let first = tokio::select! {
                biased;
                changed = self.network_changes.changed(), if !matches!(self.activity, Activity::Asleep) => {
                    if changed.is_err() {
                        break;
                    }
                    Some(ActorMsg::NetworkChanged)
                }
                m = rx.recv() => match m {
                    Some(m) => Some(m),
                    None => break,
                },
                () = async {
                    match wake {
                        Some(at) => sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => None,
                () = self.cancel.cancelled() => break,
            };
            for (p, _generation) in self.store.begin_turn() {
                self.feed(Event::Evicted(p));
            }
            let cap = self.store.pool().cap_bytes();
            if cap != self.pool_cap {
                self.pool_cap = cap;
                self.feed(Event::CapChanged { bytes: cap });
            }
            let mut stop = false;
            match first {
                Some(m) => stop |= self.handle(m, &mut done),
                None => self.feed(Event::Tick),
            }
            for _ in 1..TURN_BATCH {
                if stop {
                    break;
                }
                match rx.try_recv() {
                    Ok(m) => stop |= self.handle(m, &mut done),
                    Err(_) => break,
                }
            }
            let now = self.clock.now();
            self.sweep_readers(now);
            self.sweep_health(now);
            if !stop {
                self.update_activity();
                self.sync_peer_cap();
                if !matches!(self.activity, Activity::Asleep) && now >= self.next_rechoke {
                    self.rechoke(true);
                }
            }
            self.drain_backlog();
            self.store.end_turn();
            self.sample_rates(now);
            self.log_stats();
            if stop {
                break;
            }
        }
        // Messages still queued (or racing in) after the stop: readers opened in
        // that window must end too, not wait forever.
        rx.close();
        while let Ok(m) = rx.try_recv() {
            match m {
                ActorMsg::ReaderOpen { state, .. } => state.remove(),
                ActorMsg::Shutdown(tx) => {
                    let _ = tx.send(());
                }
                _ => {}
            }
        }
        self.shutdown().await;
        if let Some(done) = done {
            let _ = done.send(());
        }
    }

    async fn shutdown(&mut self) {
        for entry in self.peers.iter().flatten() {
            entry.cancel.cancel();
        }
        for state in self.readers.values() {
            state.remove();
        }
        self.store.shared().waiters().wake_all();
        let tasks = &mut self.tasks;
        let _ = timeout(Duration::from_secs(3), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        self.tasks.abort_all();
        self.counters.peers.store(0, Ordering::Relaxed);
        self.counters.peers_open.store(0, Ordering::Relaxed);
        self.counters.connected_seeders.store(0, Ordering::Relaxed);
        // Nothing counted since the last tick may be lost from the totals.
        self.mirror_sched();
        crate::burst::publish(
            &self.counters,
            seedpipe_sched::BurstDemand::NONE,
            self.clock.now(),
        );
        for gauge in [
            &self.counters.unchoked,
            &self.counters.pieces_resident,
            &self.counters.pieces_partial,
        ] {
            gauge.store(0, Ordering::Relaxed);
        }
        self.counters.requests_on_wire.store(0, Ordering::Relaxed);
    }

    /// Handle one message. Returns true to stop the actor.
    fn handle(&mut self, msg: ActorMsg, done: &mut Option<oneshot::Sender<()>>) -> bool {
        match msg {
            ActorMsg::Peer { slot, epoch, ev } => self.peer_event(slot, epoch, ev),
            ActorMsg::PeerGone { slot, epoch } => {
                if let Some(e) = self.entry(slot, epoch) {
                    let closing = e.closing;
                    let (addr, outbound, note) = (e.addr, e.outbound, e.note);
                    self.drop_peer(slot);
                    if outbound {
                        self.tell_closed(addr, note);
                    }
                    if !closing {
                        self.feed(Event::PeerLeft(slot));
                    }
                }
            }
            ActorMsg::NewPeer {
                conn,
                addr,
                activity,
            } => {
                if matches!(self.activity, Activity::Asleep)
                    || activity
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                {
                    return false;
                }
                let outbound = activity.is_some();
                tracing::debug!(%addr, outbound, peers = self.peers.iter().flatten().count(), "peer connected");
                self.add_peer(conn, addr, outbound);
            }
            ActorMsg::Hash(d) => {
                if d.incarnation == self.incarnation && !matches!(self.activity, Activity::Asleep) {
                    self.feed(Event::HashProgress {
                        piece: d.piece,
                        generation: d.generation,
                        upto: d.upto,
                        verdict: d.verdict,
                    });
                }
            }
            ActorMsg::ReaderOpen {
                id,
                file,
                pos,
                state,
            } => {
                self.awaken();
                if !state.prebuffer {
                    self.hand_off_prebuffers(file, pos);
                }
                self.readers.insert(id, state.clone());
                self.counters
                    .readers
                    .store(self.readers.len(), Ordering::Relaxed);
                self.start_probe(file);
                let hints = self.hints.get(&file).cloned().unwrap_or_default();
                self.feed(if state.prebuffer {
                    Event::PrebufferOpen {
                        id,
                        file,
                        pos,
                        hints,
                    }
                } else {
                    // A closed HTTP range that stops before the end of the file.
                    let end = self
                        .sched
                        .geometry()
                        .file_span(file)
                        .and_then(|span| (state.end < span.end).then_some(state.end));
                    Event::ReaderOpen {
                        id,
                        file,
                        pos,
                        end,
                        hints,
                    }
                });
                if state.prebuffer {
                    self.sync_prebuffer_target(id, &state);
                }
                if let Some(info) = self.sched.reader_info(id) {
                    state.window.store(info.readahead_bytes, Ordering::Relaxed);
                }
            }
            ActorMsg::ReaderMoved { id, pos } => {
                if self.readers.contains_key(&id) {
                    self.awaken();
                    self.feed(Event::ReaderMoved { id, pos });
                }
            }
            ActorMsg::ReaderWaiting { id, piece } => {
                if self.readers.contains_key(&id) {
                    self.awaken();
                    self.feed(Event::ReaderWaiting { id, piece });
                }
            }
            ActorMsg::ReaderClosed(id) => self.close_reader(id),
            ActorMsg::NetworkChanged => {
                self.disconnect_peers();
                self.sched.disconnect_peers();
                self.feed(Event::Tick);
                self.set_connection_phase(Some(self.cancel.child_token()));
            }
            ActorMsg::Wake => {}
            ActorMsg::Telemetry(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.telemetry());
                }
            }
            ActorMsg::Debug(reply) => {
                if !reply.is_closed() {
                    let mut lines = self.debug_lines(None);
                    let dials: Vec<String> = self
                        .counters
                        .dial_results()
                        .map(|(result, n)| format!("{result}={n}"))
                        .collect();
                    lines.push(format!(
                        "connector: known={} dialing={} {}",
                        self.counters.known_peers.load(Ordering::Relaxed),
                        self.counters.dials_in_flight(),
                        dials.join(" ")
                    ));
                    let _ = reply.send(lines.join("\n"));
                }
            }
            ActorMsg::Shutdown(tx) => {
                *done = Some(tx);
                return true;
            }
            #[cfg(any(test, feature = "test-hooks"))]
            ActorMsg::Panic => panic!("injected actor panic"),
        }
        false
    }

    fn awaken(&mut self) {
        if matches!(self.activity, Activity::Asleep) {
            self.network_changes.borrow_and_update();
            self.set_connection_phase(Some(self.cancel.child_token()));
            self.counters.asleep.store(false, Ordering::Release);
            self.counters
                .engine
                .torrent_wakes
                .fetch_add(1, Ordering::Relaxed);
            tracing::debug!(torrent = %self.meta.name, "torrent woke");
        }
        self.activity = Activity::Active;
    }

    fn update_activity(&mut self) {
        if self
            .readers
            .values()
            .any(|r| !r.paused.load(Ordering::Acquire))
        {
            self.awaken();
            return;
        }
        let now = self.clock.now();
        // Paused players keep the torrent warm; without them it sleeps soon.
        let linger = if self.readers.is_empty() {
            self.sleep_after
        } else {
            self.keep_warm.max(self.sleep_after)
        };
        match self.activity {
            Activity::Active => self.activity = Activity::Quiet(now.saturating_add(linger)),
            Activity::Quiet(at) => {
                self.activity = Activity::Quiet(at.min(now.saturating_add(linger)));
            }
            Activity::Asleep => {}
        }
        if !matches!(self.activity, Activity::Quiet(at) if now >= at) {
            return;
        }
        self.set_connection_phase(None);
        self.disconnect_peers();
        self.backlog.clear();
        self.suspend_sched(now);
        self.activity = Activity::Asleep;
        self.mirror_sched();
        crate::burst::publish(&self.counters, seedpipe_sched::BurstDemand::NONE, now);
        self.counters.asleep.store(true, Ordering::Release);
        tracing::debug!(torrent = %self.meta.name, "torrent asleep");
    }

    /// Release the scheduler's payload for sleep: everything but what paused
    /// readers protect.
    fn suspend_sched(&mut self, now: Tick) {
        let mut commands = std::mem::take(&mut self.cmds);
        self.sched.suspend(now, self.store.budget(), &mut commands);
        for command in commands.drain(..) {
            self.exec(command);
        }
        self.cmds = commands;
    }

    /// The peer count wanted now (see [`TorrentCounters::peer_cap`]).
    fn peer_cap(&self) -> usize {
        match self.activity {
            // keep_warm 0: no warm phase, the torrent sleeps after sleep_after
            // with all its peers, as before keep-warm.
            Activity::Quiet(_) if !self.readers.is_empty() && self.keep_warm > 0 => {
                WARM_PEERS.min(self.peer_target)
            }
            Activity::Active if self.burst.active(self.clock.now()) => {
                self.peer_target + Burst::extra(self.peer_target)
            }
            _ => self.peer_target,
        }
    }

    /// Publish the peer count wanted now, and drop the worst peers above it:
    /// joined peers known to be useless first (the scheduler ranks them lowest),
    /// then connections that have not joined yet (no bitfield yet), newest
    /// first, then the lowest-scoring useful peers. Nothing is known of an
    /// unjoined connection, so it goes before a measured useful peer but not
    /// before one already known to give nothing.
    fn sync_peer_cap(&mut self) {
        let cap = self.peer_cap();
        self.counters.peer_cap.store(cap, Ordering::Relaxed);
        if matches!(self.activity, Activity::Asleep) {
            return;
        }
        let open = self.peers.iter().flatten().filter(|e| !e.closing).count();
        let mut excess = open.saturating_sub(cap);
        if excess == 0 {
            return;
        }
        excess -= self.drop_worst(excess, true);
        // Replacements admitted past the cap stay while the peers they replace
        // wait for their paced slow drop (`room_for_peer`).
        if matches!(self.activity, Activity::Active)
            && self.counters.replaceable.load(Ordering::Relaxed) > 0
        {
            excess = excess.saturating_sub(self.replace_dials());
        }
        if excess == 0 {
            return;
        }
        let mut unjoined: smallvec::SmallVec<[(u64, usize); 8]> = self
            .peers
            .iter()
            .enumerate()
            .filter_map(|(slot, e)| {
                let e = e.as_ref().filter(|e| !e.closing)?;
                self.sched
                    .peer_info(PeerSlot(slot as u32))
                    .is_none()
                    .then_some((e.epoch, slot))
            })
            .collect();
        unjoined.sort_unstable_by(|a, b| b.cmp(a));
        for &(_, slot) in unjoined.iter().take(excess) {
            self.exec(Command::Disconnect {
                peer: PeerSlot(slot as u32),
                why: DropReason::Replaced,
            });
            excess -= 1;
        }
        if excess > 0 {
            self.drop_worst(excess, false);
        }
    }

    /// Disconnect up to `n` of the lowest-scoring peers (only useless ones, and
    /// one slow peer when its pacing allows, if `only_useless`) with
    /// [`DropReason::Replaced`] or [`DropReason::Slow`]. Returns how many went.
    fn drop_worst(&mut self, n: usize, only_useless: bool) -> usize {
        let now = self.clock.now();
        let mut commands = std::mem::take(&mut self.cmds);
        let dropped = self
            .sched
            .drop_worst_peers(n, only_useless, now, &mut commands);
        for command in commands.drain(..) {
            self.exec(command);
        }
        self.cmds = commands;
        if dropped > 0 {
            // Runs the queued PeerLeft notes and hands the reopened blocks out.
            self.feed(Event::Tick);
        }
        dropped
    }

    fn telemetry(&mut self) -> SchedulerTelemetry {
        let state = match self.activity {
            Activity::Active => "active",
            Activity::Quiet(_) => "quiet",
            Activity::Asleep => "asleep",
        };
        self.sample_rates(self.clock.now());
        let (partial, verified) = self.sched.piece_counts();
        let counters = self.sched.stats();
        let mut status = SchedulerTelemetry {
            state,
            verified,
            partial,
            reserved_slabs: self.sched.reserved_slabs(),
            cap_bytes: self.sched.cap_bytes(),
            readahead_secs: if state == "asleep" {
                None
            } else {
                self.sched.burst_demand().readahead_secs
            },
            timeouts: counters.timeouts,
            evictions: counters.evictions,
            dropped_slow: counters.slow_drops,
            rescue_retracts: counters.rescue_retracts,
            rescue_dups: counters.rescue_dups,
            down_bps: if state == "asleep" {
                0
            } else {
                self.rates.down
            },
            up_bps: if state == "asleep" { 0 } else { self.rates.up },
            readers: self.sched.reader_plans().collect(),
            ..SchedulerTelemetry::default()
        };
        for (i, entry) in self.peers.iter().enumerate() {
            if let Some(entry) = entry.as_ref().filter(|entry| !entry.closing)
                && let Some(peer) = self.sched.peer_info(PeerSlot(i as u32))
            {
                status.connected += 1;
                status.unchoked += usize::from(!peer.choked);
                status.inbound += usize::from(!entry.outbound);
                status.on_wire += u64::from(peer.on_wire);
                status.depth += u64::from(peer.depth);
            }
        }
        status
    }

    fn set_connection_phase(&self, phase: Option<CancellationToken>) {
        if let Some(old) = self.connection_activity.send_replace(phase) {
            old.cancel();
        }
    }

    fn disconnect_peers(&mut self) {
        for peer in self.peers.drain(..).flatten() {
            peer.cancel.cancel();
            self.smart
                .departed(SmartBan::id(peer.epoch), offender(peer.addr, peer.outbound));
        }
        self.tasks.abort_all();
        self.counters.peers.store(0, Ordering::Relaxed);
        self.counters.peers_open.store(0, Ordering::Relaxed);
        self.counters.connected_seeders.store(0, Ordering::Relaxed);
        self.counters.download_bps.store(0, Ordering::Relaxed);
        self.counters.upload_bps.store(0, Ordering::Relaxed);
    }

    fn sample_rates(&mut self, now: Tick) {
        if self.rates.sample(now, &self.counters) {
            let awake = !matches!(self.activity, Activity::Asleep);
            self.counters
                .download_bps
                .store(if awake { self.rates.down } else { 0 }, Ordering::Relaxed);
            self.counters
                .upload_bps
                .store(if awake { self.rates.up } else { 0 }, Ordering::Relaxed);
            // Only streams read the smoothed rate: a new session starts afresh.
            if self.readers.is_empty() || matches!(self.activity, Activity::Asleep) {
                self.dl_smooth = health::Smoothed::default();
            } else {
                self.dl_smooth.update(self.rates.down, now);
            }
            self.counters
                .connected_seeders
                .store(self.sched.connected_seeders(), Ordering::Relaxed);
            // Near the engine's download limit, other peers would not make the
            // download any faster: no turnover.
            let limit = self.limits.download.get();
            self.sched
                .set_link_bound(limit > 0 && self.rates.down * 5 >= limit * 4);
            let replaceable = if matches!(self.activity, Activity::Active) {
                self.sched.replaceable(now)
            } else {
                0
            };
            self.counters
                .replaceable
                .store(replaceable, Ordering::Relaxed);
            self.note_quality(now);
            self.mirror_sched();
            let demand = if awake {
                self.sched.burst_demand()
            } else {
                seedpipe_sched::BurstDemand::NONE
            };
            crate::burst::publish(&self.counters, demand, now);
        }
    }

    /// Refresh what the connector will hear about each open outbound peer when
    /// it closes: a seeder or a fast peer is worth dialling first next time.
    fn note_quality(&mut self, now: Tick) {
        for (i, entry) in self.peers.iter_mut().enumerate() {
            let Some(e) = entry.as_mut().filter(|e| e.outbound && !e.closing) else {
                continue;
            };
            if let Some((seed, fast)) = self.sched.peer_quality(PeerSlot(i as u32), now) {
                e.note = if seed || fast {
                    CloseNote::Good { seed, fast }
                } else {
                    CloseNote::Plain
                };
            }
        }
    }

    /// Add the scheduler's counts since the last call to the engine totals, and
    /// publish this torrent's scheduler counters and gauges.
    fn mirror_sched(&mut self) {
        let stats = self.sched.stats();
        self.counters
            .engine
            .mirror_sched(&mut self.sched_mirrored, stats);
        let c = &self.counters;
        c.request_timeouts.store(stats.timeouts, Ordering::Relaxed);
        c.evictions.store(stats.evictions, Ordering::Relaxed);
        c.dropped_slow.store(stats.slow_drops, Ordering::Relaxed);
        c.rescue_retracts
            .store(stats.rescue_retracts, Ordering::Relaxed);
        c.rescue_dups.store(stats.rescue_dups, Ordering::Relaxed);
        let (partial, resident) = self.sched.piece_counts();
        c.pieces_partial.store(partial, Ordering::Relaxed);
        c.pieces_resident.store(resident, Ordering::Relaxed);
        let (mut unchoked, mut on_wire) = (0, 0);
        for (i, entry) in self.peers.iter().enumerate() {
            if entry.as_ref().is_some_and(|e| !e.closing)
                && let Some(peer) = self.sched.peer_info(PeerSlot(i as u32))
            {
                unchoked += usize::from(!peer.choked);
                on_wire += u64::from(peer.on_wire);
            }
        }
        c.unchoked.store(unchoked, Ordering::Relaxed);
        c.requests_on_wire.store(on_wire, Ordering::Relaxed);
    }

    /// Every 5 s at debug level: what the scheduler sees, for tuning.
    fn log_stats(&mut self) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let now = self.clock.now();
        if now.saturating_sub(self.last_stats) < seedpipe_types::ticks::secs(5) {
            return;
        }
        let dt = now.saturating_sub(self.last_stats).max(1) as f64 / 1e6;
        self.last_stats = now;
        let got = self.counters.bytes_received.load(Ordering::Relaxed);
        let mbs = (got.saturating_sub(self.last_bytes)) as f64 / dt / 1e6;
        self.last_bytes = got;
        for line in self.debug_lines(Some(mbs)) {
            tracing::debug!("{line}");
        }
    }

    /// What the scheduler sees: each stream's first missing piece and who holds its
    /// blocks, the readers' plans and partial pieces, and the busiest peers.
    fn debug_lines(&self, got_mbs: Option<f64>) -> Vec<String> {
        let (mut peers, mut unchoked, mut snubbed, mut sampled) = (0, 0, 0, 0);
        let (mut on_wire, mut depth, mut rate, mut crit) = (0u64, 0u64, 0f64, 0u64);
        // rate, depth, on wire, rtt, base latency, critical on wire, snubbed
        type PeerLine = (f64, u32, u32, Option<u64>, Option<u64>, u32, bool);
        let mut top: Vec<PeerLine> = Vec::new();
        for (i, e) in self.peers.iter().enumerate() {
            if e.as_ref().is_none_or(|e| e.closing) {
                continue;
            }
            let Some(p) = self.sched.peer_info(PeerSlot(i as u32)) else {
                continue;
            };
            peers += 1;
            unchoked += usize::from(!p.choked);
            snubbed += usize::from(p.snubbed);
            sampled += usize::from(p.sampled);
            on_wire += p.on_wire as u64;
            depth += p.depth as u64;
            crit += p.critical_on_wire as u64;
            rate += p.rate;
            if !p.choked {
                top.push((
                    p.rate,
                    p.depth,
                    p.on_wire,
                    p.rtt,
                    p.base_lat,
                    p.critical_on_wire,
                    p.snubbed,
                ));
            }
        }
        top.sort_by(|a, b| b.0.total_cmp(&a.0));
        let ms = |t: Option<u64>| t.map_or("-".into(), |t| format!("{}ms", t / 1000));
        let top: Vec<String> = top
            .iter()
            .take(12)
            .map(|(r, d, w, rtt, base, c, snub)| {
                format!(
                    "{:.0}KB/s d{d} w{w} c{c} rtt{} base{}{}",
                    r / 1e3,
                    ms(*rtt),
                    ms(*base),
                    if *snub { " snub" } else { "" }
                )
            })
            .collect();
        let (partials, resident) = self.sched.piece_counts();
        let readers: Vec<String> = self
            .readers
            .keys()
            .filter_map(|&id| self.sched.reader_info(id).map(|r| (id, r)))
            .map(|(id, r)| {
                format!(
                    "r{} pos{} rate{:.1}MB/s win{}MiB ahead{}MiB T{}s crit{:?} urg{:?} ra{:?} ladder{}{}",
                    id.0,
                    r.pos / self.meta.geometry.piece_len() as u64,
                    r.rate_play / 1e6,
                    r.window >> 20,
                    r.readahead_bytes >> 20,
                    r.window_secs,
                    r.critical,
                    r.urgent,
                    r.readahead,
                    r.ladder,
                    if r.paused { " paused" } else { "" }
                )
            })
            .collect();
        let mut detail = self.sched.partial_detail();
        detail.sort_unstable();
        let detail: Vec<String> = detail
            .iter()
            .take(24)
            .map(|(p, r, q, s)| format!("{p}:{r}/{q}/{s}"))
            .collect();
        let st = self.sched.stats();
        let mut lines: Vec<String> = self
            .readers
            .keys()
            .map(|&id| format!("stall r{}: {}", id.0, self.sched.stall_debug(id)))
            .collect();
        lines.push(format!("readers {}", readers.join(" ; ")));
        lines.push(format!(
            "pieces partials={partials} resident={resident} first {}",
            detail.join(" ")
        ));
        lines.push(format!(
            "sched peers={peers} unchoked={unchoked} snubbed={snubbed} sampled={sampled} on_wire={on_wire} crit={crit} depth={depth} est={:.1}MB/s{} timeouts={} dups={} gated_seeks={} reserved={} cap={}MiB",
            rate / 1e6,
            got_mbs.map_or(String::new(), |m| format!(" got={m:.1}MB/s")),
            st.timeouts,
            st.duplicates,
            st.gated_seeks,
            self.sched.reserved_slabs(),
            self.sched.cap_bytes() >> 20
        ));
        lines.push(format!("top {}", top.join(" | ")));
        lines
    }

    fn close_reader(&mut self, id: ReaderId) {
        if self.readers.remove(&id).is_some() {
            self.counters
                .readers
                .store(self.readers.len(), Ordering::Relaxed);
            self.feed(Event::ReaderClosed(id));
            if matches!(self.activity, Activity::Asleep) {
                // Asleep, only paused readers keep pieces in memory.
                self.suspend_sched(self.clock.now());
            }
        }
    }

    /// Pick up reader notifications that could not be sent (inbox was full).
    fn sweep_readers(&mut self, now: Tick) {
        let mut evs = Vec::new();
        let mut closed = Vec::new();
        for (&id, st) in &self.readers {
            if st.closed.load(Ordering::Acquire) {
                closed.push(id);
                continue;
            }
            if st.prebuffer {
                // Nothing polls a prebuffer reader, so it never idles (idle_since
                // stays 0) and must not be paused: that would stop its fetching.
                // Its lease ends it instead.
                let lease = st.lease_until.load(Ordering::Acquire);
                let handoff = st.handoff_by.load(Ordering::Acquire);
                if (lease != 0 && now >= lease) || (handoff != 0 && now >= handoff) {
                    st.closed.store(true, Ordering::Release);
                    closed.push(id);
                    continue;
                }
            }
            let idle = st.idle_since.load(Ordering::Acquire);
            if !st.prebuffer
                && idle > 0
                && now.saturating_sub(idle) >= self.pause_after
                && !st.paused.swap(true, Ordering::AcqRel)
            {
                evs.push(Event::ReaderPaused(id));
            }
            let paused = st.paused.load(Ordering::Acquire);
            if st.moved_dirty.swap(false, Ordering::AcqRel) && !paused {
                evs.push(Event::ReaderMoved {
                    id,
                    pos: st.pos.load(Ordering::Acquire),
                });
            }
            let w = st.waiting_dirty.swap(0, Ordering::AcqRel);
            // Only if the reader is still at that piece (it may have moved on).
            let here = self
                .meta
                .geometry
                .piece_at(st.pos.load(Ordering::Acquire))
                .map(|p| p.get() as u64 + 1);
            if !paused && w > 0 && here == Some(w) {
                evs.push(Event::ReaderWaiting {
                    id,
                    piece: PieceIdx((w - 1) as u32),
                });
            }
        }
        for ev in evs {
            if matches!(ev, Event::ReaderMoved { .. } | Event::ReaderWaiting { .. }) {
                self.awaken();
            }
            self.feed(ev);
        }
        for id in closed {
            self.close_reader(id);
        }
        let paused = self
            .readers
            .values()
            .filter(|r| r.paused.load(Ordering::Acquire))
            .count();
        self.counters
            .readers_paused
            .store(paused, Ordering::Relaxed);
    }

    /// A player opened `file` at torrent offset `pos`. A prebuffer of the file whose
    /// warm range covers `pos` ends now, before the player's reader is planned, so
    /// the player inherits its plan through the scheduler's linger (continuation)
    /// and nothing it fetched loses protection. One elsewhere ends shortly.
    fn hand_off_prebuffers(&mut self, file: FileIdx, pos: u64) {
        let pl = self.meta.geometry.piece_len() as u64;
        let mut now_closed: smallvec::SmallVec<[ReaderId; 2]> = smallvec::SmallVec::new();
        let deadline = self.clock.now().saturating_add(PREBUFFER_HANDOFF);
        for (&id, st) in &self.readers {
            if !st.prebuffer || st.file != file || st.is_gone() {
                continue;
            }
            let at = st.pos.load(Ordering::Acquire);
            let reach = st.window.load(Ordering::Relaxed).max(pl);
            if at <= pos && pos <= at.saturating_add(reach) {
                st.closed.store(true, Ordering::Release);
                now_closed.push(id);
            } else if st.handoff_by.load(Ordering::Acquire) == 0 {
                st.handoff_by.store(deadline.max(1), Ordering::Release);
            }
        }
        for id in now_closed {
            tracing::debug!(stream = id.0, "prebuffer handed to a player");
            self.close_reader(id);
        }
    }

    /// Tell the scheduler how many bytes prebuffer `id` is asked to hold: its
    /// seconds (Auto's, from the media and download rates) at the file's media
    /// rate (1 MB/s while unknown), at most the rest of the file. Only when that
    /// changed. Also records whether the file's container probe is over.
    fn sync_prebuffer_target(&mut self, id: ReaderId, st: &ReaderState) {
        let known = self
            .hints
            .get(&st.file)
            .and_then(|h| h.bytes_per_sec)
            .filter(|&n| n > 0);
        let rate = known.unwrap_or(crate::prebuffer::DEFAULT_NEEDED);
        // A probe that cannot finish (its head never scheduled: a piece larger
        // than the pinned share of a small cache) must not hold Auto for good:
        // after `AUTO_PROBE_WAIT` it counts as over, and Auto holds the default.
        let probed = matches!(self.probes.get(&st.file), Some(Probe::Done))
            || self.clock.now().saturating_sub(st.opened) >= AUTO_PROBE_WAIT;
        st.media_probed.store(probed, Ordering::Relaxed);
        let asked = f64::from_bits(st.prebuffer_secs.load(Ordering::Relaxed));
        let secs = if asked.is_nan() {
            let download = if matches!(self.activity, Activity::Asleep) {
                0
            } else {
                self.dl_smooth.get()
            };
            crate::prebuffer::buffer_secs(seedpipe_sched::BufferAsk::Auto, known, download, probed)
                .unwrap_or(crate::prebuffer::DEFAULT_PREBUFFER_SECS)
        } else {
            asked
        };
        let remaining = st.end.saturating_sub(st.pos.load(Ordering::Acquire));
        let bytes = if secs.is_finite() && secs > 0.0 {
            ((secs * rate as f64) as u64).min(remaining)
        } else {
            0
        };
        if st.prebuffer_sent.swap(bytes, Ordering::Relaxed) != bytes {
            self.feed(Event::PrebufferTarget { id, bytes });
        }
    }

    /// About once a second: probe streamed files' containers and judge every open
    /// reader's playback health (DESIGN §9).
    fn sweep_health(&mut self, now: Tick) {
        if self.readers.is_empty() || now.saturating_sub(self.last_health) < HEALTH_EVERY {
            return;
        }
        self.last_health = now;
        let prebuffers: Vec<_> = self
            .readers
            .iter()
            .filter(|(_, st)| st.prebuffer)
            .map(|(&id, st)| (id, st.clone()))
            .collect();
        let mut files: smallvec::SmallVec<[FileIdx; 4]> = smallvec::SmallVec::new();
        for st in self.readers.values() {
            if !files.contains(&st.file) {
                files.push(st.file);
            }
        }
        for f in files {
            self.probe_file(f);
        }
        // After the probes: a probe done this sweep sizes Auto now, not a
        // second later.
        for (id, st) in prebuffers {
            self.sync_prebuffer_target(id, &st);
        }
        let asleep = matches!(self.activity, Activity::Asleep);
        // Smoothed (τ = 5 s): one bad second must not flip a verdict.
        let download = if asleep { 0 } else { self.dl_smooth.get() };
        let stall_after = self.sched.config().stall_ladder[1];
        let cap = self.sched.cap_bytes();
        let geometry = &self.meta.geometry;
        let pl = geometry.piece_len() as u64;
        let shared = self.store.shared();
        for (&id, st) in &self.readers {
            let Some(info) = self.sched.reader_info(id) else {
                continue;
            };
            st.window.store(info.readahead_bytes, Ordering::Relaxed);
            st.download_bps.store(download, Ordering::Relaxed);
            if info.paused {
                // The player stopped reading: nothing to judge until it resumes.
                continue;
            }
            let needed = self
                .hints
                .get(&st.file)
                .and_then(|h| h.bytes_per_sec)
                .or_else(|| info.rate_sampled.then_some(info.rate_play as u64))
                .filter(|&n| n > 0);
            st.needed_bps.store(needed.unwrap_or(0), Ordering::Relaxed);
            let pos = st.pos.load(Ordering::Acquire).min(st.end);
            let remaining = st.end - pos;
            // Scan as far as either answer needs: to the end when the rest fits in
            // memory, else past the readahead.
            let limit = if remaining <= cap {
                remaining
            } else {
                remaining.min(info.readahead_bytes.saturating_add(pl))
            };
            let ready = ready_from(geometry, shared, pos, pos + limit);
            let all_resident = ready >= remaining;
            let buffer_full = ready
                >= info
                    .readahead_bytes
                    .min(remaining)
                    .saturating_sub(pl)
                    .max(1);
            let waiting = st.waiting_since.load(Ordering::Acquire);
            let flowing_from = st.wait_ended.load(Ordering::Acquire).max(st.opened);
            let input = health::Input {
                age: now.saturating_sub(st.opened),
                needed,
                download,
                all_resident,
                buffer_full,
                waiting: (waiting != 0).then(|| now.saturating_sub(waiting)),
                served: st.served.load(Ordering::Relaxed),
                flowing: if waiting == 0 {
                    now.saturating_sub(flowing_from)
                } else {
                    0
                },
                stall_after,
            };
            let prev = st.health();
            let next = health::verdict(prev, &input);
            if next != prev {
                st.health.store(next.to_u8(), Ordering::Relaxed);
                if next == StreamHealth::TooSlow {
                    tracing::warn!(
                        target: "seedpipe_engine",
                        torrent = %self.meta.name,
                        file = st.file.0,
                        download_bps = download,
                        needed_bps = needed,
                        "connection too slow for smooth playback"
                    );
                } else {
                    tracing::debug!(
                        stream = id.0,
                        health = next.as_str(),
                        download_bps = download,
                        needed_bps = needed,
                        "stream health"
                    );
                }
            }
        }
    }

    /// A reader opened `file`: start probing its container unless that is under
    /// way or done. The head is pinned (fetched and protected) until the probe is
    /// done, so a stream that starts mid-file still gets it (and keeps it, when it
    /// is already in memory, until the next sweep reads it).
    fn start_probe(&mut self, file: FileIdx) {
        if self.probes.contains_key(&file) {
            return;
        }
        let Some(range) = self.probe_range(file, 0) else {
            self.probes.insert(file, Probe::Done);
            return;
        };
        self.probes.insert(file, Probe::Head);
        // Pinned even when in memory: an unpinned head could be evicted before
        // the next sweep reads it, and an Auto prebuffer waits on the probe.
        self.hints.entry(file).or_default().index.push(range);
    }

    /// The torrent range a probe step at file offset `from` reads (None if empty).
    fn probe_range(&self, file: FileIdx, from: u64) -> Option<ByteRange> {
        let f = self.meta.file(file)?;
        let end = from.saturating_add(PROBE_HEAD).min(f.len);
        (end > from).then(|| ByteRange::new(f.offset + from, f.offset + end))
    }

    /// One step of probing `file`'s container for its duration, once its head (and
    /// for an MP4 with `moov` at the end, that box) is verified. The media rate goes
    /// to the scheduler as hints for the file's readers. Until then a sweep costs a
    /// presence check of the pieces (`read_verified` copies nothing before).
    fn probe_file(&mut self, file: FileIdx) {
        let Some(&step) = self.probes.get(&file) else {
            return;
        };
        let from = match step {
            Probe::Done => return,
            Probe::Head => 0,
            Probe::Tail(at) => at,
        };
        let Some(range) = self.probe_range(file, from) else {
            self.finish_probe(file, step, None, None, None);
            return;
        };
        let Some(bytes) = self.read_verified(range.start, range.end) else {
            return;
        };
        let len = self.meta.file(file).map_or(0, |f| f.len);
        // The seek index (MKV Cues, MP4 moov), as a torrent range.
        let index = probe::index_range(&bytes, len.saturating_sub(from))
            .map(|r| ByteRange::new(range.start + r.start, range.start + r.end));
        if let Some(d) = probe::duration(&bytes) {
            let secs = d.as_secs_f64();
            let rate = (len as f64 / secs) as u64;
            let rate = (secs >= 1.0 && rate > 0).then_some(rate);
            if let Some(rate) = rate {
                tracing::debug!(
                    torrent = %self.meta.name,
                    file = file.0,
                    duration_s = secs as u64,
                    bytes_per_sec = rate,
                    "media rate probed"
                );
            }
            self.finish_probe(file, step, rate, None, index);
            return;
        }
        let tail = match (step, probe::mp4_tail_offset(&bytes)) {
            (Probe::Head, Some(at)) if at < len => Some(at),
            _ => None,
        };
        self.finish_probe(file, step, None, tail, index);
    }

    /// End probe `step` of `file`: unpin what it read, record the media rate, pin
    /// the seek `index` it found for as long as the file is read (the scheduler
    /// fetches it right after the head), and go on to the MP4 tail at `tail`
    /// (pinned until probed) or be done. Readers of the file get the new hints.
    fn finish_probe(
        &mut self,
        file: FileIdx,
        step: Probe,
        rate: Option<u64>,
        tail: Option<u64>,
        index: Option<ByteRange>,
    ) {
        let from = match step {
            Probe::Done => return,
            Probe::Head => 0,
            Probe::Tail(at) => at,
        };
        let done_pin = self.probe_range(file, from);
        let next_pin = tail.and_then(|at| self.probe_range(file, at));
        self.probes
            .insert(file, tail.map_or(Probe::Done, Probe::Tail));
        let hints = self.hints.entry(file).or_default();
        let before = hints.clone();
        if let Some(pin) = done_pin {
            hints.index.retain(|r| *r != pin);
        }
        if let Some(pin) = next_pin {
            hints.index.push(pin);
        }
        if let Some(ix) = index.filter(|ix| !hints.index.contains(ix)) {
            hints.index.push(ix);
        }
        if rate.is_some() {
            hints.bytes_per_sec = rate;
        }
        if *hints == before {
            return;
        }
        let hints = hints.clone();
        if hints == MediaHints::default() {
            self.hints.remove(&file);
        }
        self.feed(Event::ReaderHints { file, hints });
    }

    /// A copy of verified bytes `start..end` (torrent offsets), or None if any piece
    /// of the range is not in memory. Only the prober uses it (a few MiB, once).
    fn read_verified(&self, start: u64, end: u64) -> Option<Vec<u8>> {
        let geometry = &self.meta.geometry;
        let shared = self.store.shared();
        let pieces = geometry.pieces_for(ByteRange::new(start, end));
        if !pieces.clone().all(|p| shared.has(PieceIdx(p))) {
            return None;
        }
        let mut out = Vec::with_capacity(usize::try_from(end - start).ok()?);
        let mut at = start;
        while at < end {
            let piece = geometry.piece_at(at)?;
            let v = shared.get(piece)?;
            let base = geometry.piece_range(piece).start;
            let off = u32::try_from(at - base).ok()?;
            let max = u32::try_from((end - at).min(u64::from(u32::MAX))).ok()?;
            let frame = v.slice(off, max);
            if frame.is_empty() {
                return None;
            }
            out.extend_from_slice(&frame);
            at += frame.len() as u64;
        }
        Some(out)
    }

    fn entry(&self, slot: PeerSlot, epoch: u64) -> Option<&PeerEntry> {
        self.peers
            .get(slot.0 as usize)
            .and_then(Option::as_ref)
            .filter(|e| e.epoch == epoch)
    }

    fn add_peer(&mut self, conn: PeerConnection<BoxConn>, addr: SocketAddr, outbound: bool) {
        let banned = self
            .banned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refuses(addr, outbound);
        if banned || self.cancel.is_cancelled() || !self.room_for_peer() {
            if outbound {
                self.tell_closed(addr, CloseNote::Plain);
            }
            return;
        }
        let slot = match self.peers.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.peers.push(None);
                self.peers.len() - 1
            }
        };
        self.next_epoch += 1;
        let cancel = self.cancel.child_token();
        let entry = PeerEntry {
            epoch: self.next_epoch,
            addr,
            outbox: Arc::new(Outbox::new(cancel.clone())),
            unchoked: Arc::new(AtomicBool::new(false)),
            interested: false,
            cancel,
            closing: false,
            fast: false,
            outbound,
            received: 0,
            note: CloseNote::Plain,
        };
        let ctx = PeerCtx {
            slot: PeerSlot(slot as u32),
            epoch: entry.epoch,
            outbox: entry.outbox.clone(),
            shared: self.store.shared().clone(),
            geom: self.meta.geometry.clone(),
            tx: self.tx.clone(),
            unchoked: entry.unchoked.clone(),
            cancel: entry.cancel.clone(),
            counters: self.counters.clone(),
            uploads: self.uploads.clone(),
            addr,
            outbound,
            swarm: self.swarm.clone(),
            limits: self.limits.clone(),
        };
        self.peers[slot] = Some(entry);
        self.count_peers();
        self.tasks.spawn(peer::run(conn, ctx));
        // Reap finished peer tasks so the set does not grow.
        while self.tasks.try_join_next().is_some() {}
    }

    /// Whether a new connection may take a slot: below the cap, or at it while a
    /// reader plays and a useless or slow peer can be replaced: dropped here,
    /// or, while slow drops wait for their pacing, later (the newcomer stays
    /// as overflow, at most `replace_dials` past the cap; `sync_peer_cap`).
    fn room_for_peer(&mut self) -> bool {
        let cap = self.peer_cap();
        let (mut slots, mut open) = (0, 0);
        for e in self.peers.iter().flatten() {
            slots += 1;
            open += usize::from(!e.closing);
        }
        if slots < cap {
            return true;
        }
        open >= cap
            && slots < cap + self.replace_dials()
            && matches!(self.activity, Activity::Active)
            && (self.drop_worst(1, true) == 1 || self.sched.replaceable(self.clock.now()) > 0)
    }

    fn replace_dials(&self) -> usize {
        self.counters.replace_dials.load(Ordering::Relaxed)
    }

    fn tell_closed(&self, addr: SocketAddr, note: CloseNote) {
        if let Some(tx) = &self.closed {
            // Lossy only if 1024 notices are queued; such an address then just
            // stays out of the redial set.
            let _ = tx.try_send((addr, note));
        }
    }

    fn drop_peer(&mut self, slot: PeerSlot) {
        let Some(entry) = self.peers.get_mut(slot.0 as usize).and_then(Option::take) else {
            return;
        };
        entry.cancel.cancel();
        self.smart.departed(
            SmartBan::id(entry.epoch),
            offender(entry.addr, entry.outbound),
        );
        let was_unchoked = entry.unchoked.load(Ordering::Acquire);
        self.count_peers();
        if was_unchoked {
            self.rechoke(false);
        }
    }

    /// Publish the peer slots in use and the peers not being disconnected. A
    /// closing peer keeps its slot (and counts against the target) until its
    /// task ends.
    fn count_peers(&self) {
        let (mut slots, mut open) = (0, 0);
        for e in self.peers.iter().flatten() {
            slots += 1;
            open += usize::from(!e.closing);
        }
        self.counters.peers.store(slots, Ordering::Relaxed);
        self.counters.peers_open.store(open, Ordering::Relaxed);
    }

    fn peer_event(&mut self, slot: PeerSlot, epoch: u64, ev: PeerEv) {
        let Some(entry) = self.entry(slot, epoch) else {
            return;
        };
        if entry.closing && !matches!(ev, PeerEv::Block { .. }) {
            return;
        }
        let ev = match ev {
            PeerEv::Joined {
                has,
                fast,
                reqq,
                listen,
            } => {
                let mut origin = SocketAddr::from(([0, 0, 0, 0], 0));
                if let Some(e) = self.peers.get_mut(slot.0 as usize).and_then(Option::as_mut) {
                    e.fast = fast;
                    origin = parole_key(e.addr, e.outbound, listen);
                }
                Event::PeerJoined {
                    peer: slot,
                    has,
                    fast,
                    reqq,
                    origin,
                }
            }
            PeerEv::Reqq(reqq) => Event::PeerReqq { peer: slot, reqq },
            PeerEv::Have(i) => Event::Have {
                peer: slot,
                piece: PieceIdx(i),
            },
            PeerEv::HaveAll => Event::HaveAll { peer: slot },
            PeerEv::Choked => Event::Choked(slot),
            PeerEv::Unchoked => {
                tracing::debug!(slot = slot.0, "peer unchoked us");
                Event::Unchoked(slot)
            }
            PeerEv::Rejected(key, refused) => Event::Rejected {
                peer: slot,
                key,
                refused,
            },
            PeerEv::Block {
                key,
                generation,
                dup,
            } => {
                let len = self.meta.geometry.block_size(key) as u64;
                if let Some(e) = self.peers.get_mut(slot.0 as usize).and_then(Option::as_mut) {
                    e.received += len;
                }
                if !dup && self.sched.piece_generation(key.piece) == Some(generation) {
                    let blocks = self.meta.geometry.blocks_in(key.piece);
                    self.smart
                        .sent(key.piece.get(), key.block, blocks, SmartBan::id(epoch));
                }
                let (counter, total) = if dup {
                    (
                        &self.counters.dup_bytes,
                        &self.counters.engine.duplicate_bytes,
                    )
                } else {
                    (
                        &self.counters.bytes_received,
                        &*self.counters.engine.downloaded_bytes,
                    )
                };
                counter.fetch_add(len, Ordering::Relaxed);
                total.fetch_add(len, Ordering::Relaxed);
                Event::BlockDone {
                    peer: slot,
                    key,
                    generation,
                    dup,
                }
            }
            PeerEv::Sent(key) => Event::Sent { peer: slot, key },
            PeerEv::Interested(on) => {
                if let Some(e) = self.peers.get_mut(slot.0 as usize).and_then(Option::as_mut) {
                    e.interested = on;
                }
                self.rechoke(false);
                return;
            }
        };
        self.feed(ev);
    }

    /// Upload slots (see [`choke`]). The periodic pass (`full`) gives the regular
    /// slots to the interested peers that sent us the most since the last one and
    /// rotates the optimistic slot when due. Otherwise only peers that lost
    /// interest (or are closing) are choked, and a free slot goes to the best
    /// candidate at once.
    fn rechoke(&mut self, full: bool) {
        let now = self.clock.now();
        let cands: smallvec::SmallVec<[choke::Cand; 16]> = self
            .peers
            .iter()
            .enumerate()
            .filter_map(|(slot, e)| {
                let e = e.as_ref()?;
                Some(choke::Cand {
                    slot,
                    eligible: e.interested && !e.closing,
                    received: e.received,
                    unchoked: e.unchoked.load(Ordering::Acquire),
                })
            })
            .collect();
        let regular = choke::regular(&cands, UPLOAD_SLOTS);
        let eligible = |slot: usize| cands.iter().any(|c| c.slot == slot && c.eligible);
        let mut optimistic = self
            .optimistic
            .and_then(|epoch| {
                self.peers
                    .iter()
                    .position(|e| e.as_ref().is_some_and(|e| e.epoch == epoch))
            })
            .filter(|&slot| eligible(slot) && !regular.contains(&slot));
        let rotate = full && now >= self.next_optimistic;
        if rotate || optimistic.is_none() {
            optimistic = choke::next_optimistic(&cands, &regular, self.optimistic_at);
            if let Some(slot) = optimistic {
                self.optimistic_at = slot;
            }
            if rotate {
                self.next_optimistic = now.saturating_add(OPTIMISTIC_EVERY);
            }
        }
        self.optimistic = optimistic
            .and_then(|slot| self.peers.get(slot)?.as_ref())
            .map(|e| e.epoch);
        let wanted = |slot: usize| regular.contains(&slot) || optimistic == Some(slot);
        let mut open = cands.iter().filter(|c| c.unchoked).count();
        for (slot, e) in self.peers.iter().enumerate() {
            let Some(e) = e else { continue };
            let free = !e.interested || e.closing;
            if e.unchoked.load(Ordering::Acquire) && !wanted(slot) && (full || free) {
                open -= 1;
                e.unchoked.store(false, Ordering::Release);
                let dropped = e.outbox.clear_uploads();
                e.outbox.control(Ctl::Choke(true));
                // BEP 6: a choke no longer cancels requests; reject each one.
                if e.fast {
                    for (index, begin, len) in dropped {
                        e.outbox.control(Ctl::Reject { index, begin, len });
                    }
                }
            }
        }
        for slot in regular.iter().copied().chain(optimistic) {
            let Some(e) = self.peers.get(slot).and_then(Option::as_ref) else {
                continue;
            };
            if !e.unchoked.load(Ordering::Acquire) && open < UPLOAD_SLOTS + 1 {
                open += 1;
                e.unchoked.store(true, Ordering::Release);
                e.outbox.control(Ctl::Choke(false));
            }
        }
        if full {
            for e in self.peers.iter_mut().flatten() {
                e.received = 0;
            }
            self.next_rechoke = now.saturating_add(RECHOKE_EVERY);
        }
    }

    /// Run `ev` and everything it causes through the scheduler, executing commands.
    fn feed(&mut self, ev: Event) {
        self.local.push_back(ev);
        while let Some(ev) = self.local.pop_front() {
            let now = self.clock.now();
            let mut cmds = std::mem::take(&mut self.cmds);
            self.sched.on(ev, now, self.store.budget(), &mut cmds);
            for c in cmds.drain(..) {
                self.exec(c);
            }
            self.cmds = cmds;
        }
    }

    fn outbox(&self, peer: PeerSlot) -> Option<&Arc<Outbox>> {
        self.peers
            .get(peer.0 as usize)
            .and_then(Option::as_ref)
            .map(|e| &e.outbox)
    }

    fn exec(&mut self, cmd: Command) {
        let geom = self.meta.geometry.clone();
        match cmd {
            Command::Request {
                peer,
                key,
                generation,
                critical,
            } => {
                // The partial instance must exist before any block can arrive.
                if self.store.begin(key.piece, generation).is_none() {
                    return;
                }
                if let Some(o) = self.outbox(peer) {
                    o.request(Req {
                        key,
                        generation,
                        len: geom.block_size(key),
                        critical,
                    });
                }
            }
            Command::Retract { peer, key } | Command::Cancel { peer, key } => {
                if let Some(o) = self.outbox(peer) {
                    o.cancel(key, geom.block_size(key), seedpipe_types::Gen(0));
                }
            }
            Command::Interest { peer, on } => {
                if let Some(o) = self.outbox(peer) {
                    o.control(Ctl::Interested(on));
                }
            }
            Command::Hash {
                piece,
                generation,
                from: _,
                to,
                inline_finish,
            } => {
                let Some(partial) = self
                    .store
                    .partial(piece)
                    .filter(|p| p.generation() == generation)
                else {
                    return;
                };
                let expected = (to == partial.len())
                    .then(|| self.meta.piece_hash(piece).copied())
                    .flatten();
                let job = HashJob {
                    piece: partial,
                    to,
                    expected,
                    reply: self.tx.clone(),
                    incarnation: self.incarnation,
                };
                if inline_finish {
                    let d = hash::run(&job);
                    self.local.push_back(Event::HashProgress {
                        piece: d.piece,
                        generation: d.generation,
                        upto: d.upto,
                        verdict: d.verdict,
                    });
                } else if self.backlog.is_empty() {
                    if let Err(job) = self.hash.submit(job) {
                        self.backlog.push_back(job);
                        self.hash.wake_when_free(&self.tx);
                    }
                } else {
                    self.backlog.push_back(job);
                }
            }
            Command::Publish { piece, generation } => match self.store.publish(piece, generation) {
                Ok(verified) => {
                    self.smart.take_senders(piece.get());
                    self.counters
                        .pieces_verified
                        .fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .engine
                        .pieces_verified
                        .fetch_add(1, Ordering::Relaxed);
                    for e in self.peers.iter().flatten() {
                        e.outbox.control(Ctl::Have(piece.get()));
                    }
                    if self.smart.suspected(piece.get()) {
                        self.judge_senders(piece, &verified);
                    }
                }
                Err(e) => {
                    self.smart.take_senders(piece.get());
                    tracing::error!(%piece, ?e, "publish refused");
                }
            },
            Command::Reset {
                piece,
                new_generation: _,
                strike,
            } => {
                let partial = self.store.partial(piece);
                let failed = partial.as_ref().is_some_and(|p| p.verdict() == Some(false));
                let senders = self.smart.take_senders(piece.get());
                if let (true, Some(partial), Some(senders)) = (failed, partial, senders) {
                    let mut suspects = Vec::new();
                    for (block, &id) in senders.iter().enumerate() {
                        let block = block as u16;
                        let Some(who) = (id != 0).then(|| self.offender(id)).flatten() else {
                            continue;
                        };
                        if let Some(digest) =
                            partial.with_filled_block(block, |bytes| self.smart.digest(bytes))
                        {
                            suspects.push(Suspect {
                                block,
                                digest,
                                id,
                                who,
                            });
                        }
                    }
                    self.smart.failed(piece.get(), suspects);
                }
                if failed {
                    self.counters.pieces_failed.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .engine
                        .hash_failures
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(%piece, ?strike, "piece failed its hash");
                }
                self.store.reset(piece);
            }
            Command::MarkEvictable { piece, on } => {
                self.store.mark_evictable(piece, on, self.clock.now());
            }
            Command::Evict(piece) => {
                self.store.evict(piece);
            }
            Command::Escalate { reader, level } => {
                // Ladder: 1 s widen dup, 3 s poke discovery, 10 s warn (DESIGN §10).
                self.counters
                    .engine
                    .watchdog_escalations
                    .inc(usize::from(level).saturating_sub(1));
                if level >= 3 {
                    self.counters.stalls.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .engine
                        .stall_warnings
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        stream = reader.0,
                        level,
                        "stream stuck: waiting for data over 10 s"
                    );
                } else {
                    tracing::info!(stream = reader.0, level, "stream waiting for data");
                }
            }
            Command::Fail { reader, err } => {
                tracing::warn!(stream = reader.0, ?err, "stream failed: no data, giving up");
                if let Some(st) = self.readers.get(&reader) {
                    let StreamError::StallTimeout { cause, .. } = err;
                    self.counters.engine.stream_failures.inc(cause as usize);
                    st.fail(err);
                }
            }
            Command::Disconnect { peer, why } => {
                let Some(e) = self
                    .peers
                    .get_mut(peer.0 as usize)
                    .and_then(Option::as_mut)
                    .filter(|e| !e.closing)
                else {
                    return;
                };
                if why == DropReason::BadData {
                    add_ban(
                        &self.banned,
                        &self.counters.banned_ips,
                        offender(e.addr, e.outbound),
                    );
                }
                tracing::debug!(addr = %e.addr, ?why, "peer dropped");
                if why == DropReason::Slow {
                    e.note = CloseNote::Slow;
                }
                e.closing = true;
                e.cancel.cancel();
                e.interested = false;
                if e.unchoked.swap(false, Ordering::AcqRel) {
                    e.outbox.clear_uploads();
                    self.rechoke(false);
                }
                self.count_peers();
                self.local.push_back(Event::PeerLeft(peer));
            }
            Command::Discover(why) => {
                if why == Poke::Stall
                    && matches!(self.activity, Activity::Active)
                    && self.burst.start(self.clock.now())
                {
                    let cap = self.peer_cap();
                    tracing::debug!(cap, "reader starving: dialling past the peer target");
                    // Before the poke, so the connector sees the raised cap.
                    self.counters.peer_cap.store(cap, Ordering::Relaxed);
                }
                self.poke.notify_one();
            }
        }
    }

    /// `piece` failed before and has now verified: ban whoever sent a block of
    /// the failed copy that differs from the verified bytes.
    fn judge_senders(&mut self, piece: PieceIdx, verified: &seedpipe_store::VerifiedPiece) {
        let geom = &self.meta.geometry;
        let smart = &mut self.smart;
        let digests: Vec<u64> = (0..geom.blocks_in(piece))
            .map(|b| {
                let key = seedpipe_types::BlockKey::new(piece.get(), b);
                let off = u32::from(b) * seedpipe_types::BLOCK_LEN;
                smart.digest(&verified.slice(off, geom.block_size(key)))
            })
            .collect();
        let bad = smart.verified(piece.get(), |b| digests.get(usize::from(b)).copied());
        for (id, who) in bad {
            tracing::warn!(%who, %piece, "peer banned: it sent bad data for a piece that verified later");
            self.ban(id, who);
        }
    }

    /// Whom to ban for the peer smart-ban knows as `id`, connected or gone lately.
    fn offender(&self, id: u32) -> Option<SocketAddr> {
        self.peers
            .iter()
            .flatten()
            .find(|e| SmartBan::id(e.epoch) == id)
            .map(|e| offender(e.addr, e.outbound))
            .or_else(|| self.smart.departed_who(id))
    }

    /// Ban the peer smart-ban knows as `id` for bad data: it is dropped if still
    /// connected, and `who` may not connect again (as a strike-rule ban: other
    /// connections from that address stay unless the ban covers them).
    fn ban(&mut self, id: u32, who: SocketAddr) {
        add_ban(&self.banned, &self.counters.banned_ips, who);
        let slots: smallvec::SmallVec<[usize; 2]> = self
            .peers
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.as_ref()
                    .is_some_and(|e| !e.closing && SmartBan::id(e.epoch) == id)
            })
            .map(|(slot, _)| slot)
            .collect();
        for slot in slots {
            self.exec(Command::Disconnect {
                peer: PeerSlot(slot as u32),
                why: DropReason::BadData,
            });
        }
    }

    fn drain_backlog(&mut self) {
        while let Some(job) = self.backlog.pop_front() {
            if let Err(job) = self.hash.submit(job) {
                self.backlog.push_front(job);
                // The pool is shared: another torrent's job may free the slot, so ask
                // to be woken rather than waiting for our own next message.
                self.hash.wake_when_free(&self.tx);
                break;
            }
        }
    }
}

/// Record a ban for bad data ([`BanList::ban`]) and count the entries.
fn add_ban(banned: &std::sync::Mutex<BanList>, count: &AtomicUsize, who: SocketAddr) {
    let mut banned = banned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if banned.ban(who) {
        tracing::debug!(%who, "banned for bad data (port 0: the whole IP)");
    }
    count.store(banned.len(), Ordering::Relaxed);
}

/// Contiguous verified bytes from torrent offset `start` toward `end`.
pub(crate) fn ready_from(
    geometry: &seedpipe_types::Geometry,
    shared: &seedpipe_store::TorrentShared,
    start: u64,
    end: u64,
) -> u64 {
    let mut next = start;
    while next < end {
        let Some(piece) = geometry.piece_at(next) else {
            break;
        };
        if !shared.has(piece) {
            break;
        }
        next = geometry.piece_range(piece).end.min(end);
    }
    next - start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dial_burst_is_bounded_and_spaced() {
        let mut b = Burst::default();
        let t0 = ticks::secs(100);
        assert!(!b.active(t0));
        assert!(b.start(t0));
        assert!(b.active(t0 + BURST_FOR - 1));
        assert!(!b.active(t0 + BURST_FOR), "the burst ends on its own");
        assert!(!b.start(t0 + BURST_FOR), "no new burst right after one");
        assert!(!b.active(t0 + BURST_FOR));
        assert!(b.start(t0 + BURST_EVERY));
        assert!(b.active(t0 + BURST_EVERY));
        assert_eq!(Burst::extra(40), 10);
        assert_eq!(Burst::extra(2), 4);
    }

    #[test]
    fn dials_are_counted_by_origin_and_outcome() {
        use crate::metrics::DialResult;
        let counters = TorrentCounters::default();
        counters.dial(DialResult::Ok, Origin::Tracker);
        counters.dial(DialResult::Timeout, Origin::Dht);
        counters.dial(DialResult::Reset, Origin::Dht);
        counters.dial(DialResult::HandshakeFailed, Origin::Dht);
        counters.dial(DialResult::Refused, Origin::PexReachable);
        counters.dial(DialResult::Unreachable, Origin::PexReachable);
        let by_origin: Vec<_> = counters.dial_origins().collect();
        assert_eq!(
            by_origin,
            [
                ("tracker", [1, 0, 0, 0, 0]),
                ("pex_reachable", [0, 0, 1, 0, 1]),
                ("dht", [0, 1, 0, 2, 0]),
            ]
        );
        let total: u64 = counters.dial_results().map(|(_, n)| n).sum();
        assert_eq!(total, 6, "the totals by result count each dial too");
    }
}
