//! Parallel peer discovery and magnet metadata retrieval.

#[cfg(feature = "blocklist")]
mod blocklist;
mod lsd;
mod magnet;
mod network;
mod peer_book;
mod tls;

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures::{
    FutureExt, StreamExt,
    future::{self, BoxFuture},
    stream::{self, BoxStream, FuturesUnordered},
};
use seedpipe_wire::{
    BoxConn, Capabilities, DialError, DialStep, Dialer, Encryption, Handshake, Id20, MetadataError,
    Patience, PeerConnection, fetch_metadata_with_pex,
};
use tokio::sync::{Notify, broadcast, mpsc};

#[cfg(feature = "blocklist")]
pub use blocklist::{Blocklist, ParseReport};
pub use lsd::LsdSource;
pub use magnet::parse_magnet;
#[cfg(feature = "proxy")]
pub use network::TrackerEgress;
pub use network::{DhtNode, DhtNodes, DhtSource, TrackerClients, TrackerSource};
pub use peer_book::{Origin, PeerBook};
#[cfg(feature = "proxy")]
pub use tls::http_client_via;
pub use tls::{http_client, install_crypto_provider};

const MAX_DISCOVERY_PEERS: usize = 4096;
/// Matches the desktop dialer budget; measured faster than 8 on public swarms.
const DIAL_CONCURRENCY: usize = 32;

#[derive(Clone)]
pub struct SourceCtx {
    pub peer_id: Id20,
    /// The port peers can reach us on; 0 when not listening (outbound only).
    pub port: u16,
    /// What the torrent transferred, for tracker announces; `None` while the
    /// metadata is unknown (a magnet being resolved).
    pub stats: Option<Arc<dyn TransferStats>>,
}

/// What a torrent has transferred, as a tracker announce reports it (BEP 3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transfer {
    pub uploaded: u64,
    pub downloaded: u64,
    /// Bytes we do not have.
    pub left: u64,
}

pub trait TransferStats: Send + Sync {
    fn transfer(&self) -> Transfer;
}

pub trait PeerSource: Send + Sync {
    fn start(&self, info_hash: Id20, context: SourceCtx) -> BoxStream<'static, SocketAddr>;

    /// What kind of source this is, for the order of dials and their stats.
    fn origin(&self) -> Origin {
        Origin::Other
    }

    /// Whether loopback and link-local addresses from this source are dialled:
    /// it is configured, or vets them itself (a [`TrackerSource`] keeps them only
    /// from trackers on this host or link). Others' are dropped: a remote tracker,
    /// DHT node or peer naming them points us at this host or its link, not at
    /// the swarm.
    fn local(&self) -> bool {
        false
    }

    /// Whether the user configured this source (manual peers). Only then may
    /// peers name loopback and link-local addresses over PEX: a torrent or magnet
    /// cannot opt in by listing a tracker on this host.
    fn configured(&self) -> bool {
        false
    }

    /// Leave the swarm (a tracker `stopped` announce): the torrent is removed or
    /// the engine stops. Best effort and bounded.
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(future::ready(()))
    }

    /// Addresses that answered a moment ago (the metadata lookup's peers): the
    /// torrent puts them in its peer book as live, so they are dialled first and
    /// with full patience. Most sources have none.
    fn seeds(&self) -> &[SocketAddr] {
        &[]
    }

    /// Addresses that failed a moment ago: the torrent tries them after every
    /// other one. Most sources have none.
    fn failed(&self) -> &[SocketAddr] {
        &[]
    }

    /// Peers the source is connected to, for the torrent to use from now on;
    /// none are left. Most sources have none.
    fn take_connected(&self) -> Vec<Connected> {
        Vec::new()
    }

    /// The local addresses changed: the next [`PeerSource::start`] announces
    /// afresh, from the new addresses, instead of joining a running announce.
    fn network_changed(&self) {}

    /// A stream is starving: ask for more peers now instead of at the next
    /// interval, as often as the source finds fair. Never called for a private
    /// torrent, whose tracker may count announces ahead of its interval against us. What it learns reaches the
    /// streams [`PeerSource::start`] returned.
    fn refresh(&self) {}
}

/// A loopback or link-local address (IPv4-mapped included).
pub fn is_local(ip: IpAddr) -> bool {
    let v4 = |ip: std::net::Ipv4Addr| ip.is_loopback() || ip.is_link_local();
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unicast_link_local() || ip.to_ipv4_mapped().is_some_and(v4)
        }
    }
}

pub struct ManualSource(Vec<SocketAddr>);

impl ManualSource {
    pub fn new(peers: Vec<SocketAddr>) -> Self {
        Self(peers)
    }
}

impl PeerSource for ManualSource {
    fn start(&self, _: Id20, _: SourceCtx) -> BoxStream<'static, SocketAddr> {
        stream::iter(self.0.clone()).boxed()
    }

    /// Configured, not discovered.
    fn local(&self) -> bool {
        true
    }

    fn configured(&self) -> bool {
        true
    }
}

/// A peer connected and handshaken, and where it is.
pub type Connected = (SocketAddr, PeerConnection<BoxConn>);

/// What the metadata lookup leaves the torrent ([`MetadataProgress::take_warm`]):
/// the peers still connected, the addresses that answered (dialled first), those that
/// failed (dialled last), and the others it heard of. Discovered, not configured:
/// local filtering stays as it is. Its stream has the others only once: they are not
/// discovered again on every restart of discovery.
#[derive(Default)]
pub struct WarmSource {
    seeds: Vec<SocketAddr>,
    failed: Vec<SocketAddr>,
    connected: Mutex<Vec<Connected>>,
    heard_of: Mutex<Vec<SocketAddr>>,
}

impl PeerSource for WarmSource {
    fn start(&self, _: Id20, _: SourceCtx) -> BoxStream<'static, SocketAddr> {
        stream::iter(std::mem::take(&mut *lock(&self.heard_of))).boxed()
    }

    fn seeds(&self) -> &[SocketAddr] {
        &self.seeds
    }

    fn failed(&self) -> &[SocketAddr] {
        &self.failed
    }

    fn take_connected(&self) -> Vec<Connected> {
        std::mem::take(&mut *lock(&self.connected))
    }

    fn origin(&self) -> Origin {
        Origin::Lookup
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone)]
pub struct PexSource {
    updates: broadcast::Sender<(Id20, SocketAddr)>,
}

impl Default for PexSource {
    fn default() -> Self {
        Self::new()
    }
}

impl PexSource {
    pub fn new() -> Self {
        Self {
            updates: broadcast::channel(256).0,
        }
    }

    pub fn submit(&self, info_hash: Id20, addr: SocketAddr) {
        let _ = self.updates.send((info_hash, addr));
    }

    pub fn submit_added(&self, info_hash: Id20, peers: impl IntoIterator<Item = SocketAddr>) {
        for addr in peers {
            self.submit(info_hash, addr);
        }
    }
}

impl PeerSource for PexSource {
    fn start(&self, info_hash: Id20, _: SourceCtx) -> BoxStream<'static, SocketAddr> {
        stream::unfold(self.updates.subscribe(), move |mut updates| async move {
            loop {
                match updates.recv().await {
                    Ok((hash, addr)) if hash == info_hash => return Some((addr, updates)),
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .boxed()
    }

    fn origin(&self) -> Origin {
        Origin::Pex
    }
}

/// Every source's candidates, each once, with the source's [`Origin`].
pub fn discover(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
) -> BoxStream<'static, (SocketAddr, Origin)> {
    dedup(start_all(info_hash, context, sources))
}

fn start_all(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
) -> BoxStream<'static, (SocketAddr, Origin)> {
    stream::select_all(sources.iter().map(|source| {
        let candidates = contained(source.as_ref(), info_hash, context.clone());
        let origin = source.origin();
        let candidates = if source.local() {
            candidates
        } else {
            candidates
                .filter(|addr| future::ready(!is_local(addr.ip())))
                .boxed()
        };
        candidates.map(move |addr| (addr, origin)).boxed()
    }))
    .boxed()
}

/// `source`'s candidates, ending them if the source panics: one faulty source
/// must not take down the task that drives discovery for the torrent.
fn contained(
    source: &dyn PeerSource,
    info_hash: Id20,
    context: SourceCtx,
) -> BoxStream<'static, SocketAddr> {
    let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        source.start(info_hash, context)
    }));
    let Ok(candidates) = started else {
        tracing::error!("a peer source panicked when started; skipping it");
        return stream::empty().boxed();
    };
    std::panic::AssertUnwindSafe(candidates)
        .catch_unwind()
        .scan((), |(), item| {
            if item.is_err() {
                tracing::error!("a peer source panicked; skipping it");
            }
            future::ready(item.ok())
        })
        .boxed()
}

/// Normalize, filter and deduplicate candidates. A repeat comes through only
/// from a more promising source than before, so the peer book moves the
/// address to it ([`PeerBook::add_from`]); at most once per dial class.
fn dedup(
    candidates: BoxStream<'static, (SocketAddr, Origin)>,
) -> BoxStream<'static, (SocketAddr, Origin)> {
    let mut seen = HashMap::new();
    candidates
        .filter_map(move |(addr, origin)| {
            let addr = normalize(addr);
            let pass = valid_peer(addr)
                && match seen.entry(addr) {
                    Entry::Vacant(entry) => {
                        entry.insert(origin);
                        true
                    }
                    Entry::Occupied(mut entry) => {
                        let better = origin.class() < entry.get().class();
                        if better {
                            entry.insert(origin);
                        }
                        better
                    }
                };
            future::ready(pass.then_some((addr, origin)))
        })
        .take(MAX_DISCOVERY_PEERS)
        .boxed()
}

/// Counts work that may still produce PEX candidates: queued candidates, dials and live
/// sessions. Discovery may end only when external sources are done and this reaches zero.
#[derive(Default)]
struct Inflight {
    count: AtomicUsize,
    external_done: AtomicBool,
    changed: Notify,
}

struct InflightGuard(Arc<Inflight>);

impl Inflight {
    fn enter(self: &Arc<Self>) -> InflightGuard {
        self.count.fetch_add(1, Ordering::AcqRel);
        InflightGuard(self.clone())
    }

    fn finish_external(&self) {
        self.external_done.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }

    async fn idle(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.external_done.load(Ordering::Acquire) && self.count.load(Ordering::Acquire) == 0
            {
                return;
            }
            changed.await;
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.changed.notify_waiters();
        }
    }
}

const PEX_QUEUE: usize = 256;

/// What a metadata lookup has done so far, for callers that report on a
/// lookup while it runs, and what it leaves behind.
#[derive(Default)]
pub struct MetadataProgress {
    /// Addresses that took a connection, whatever came of it.
    reachable: Mutex<HashSet<SocketAddr>>,
    /// Those whose handshake is still going on, the latest last.
    handshaking: Mutex<Vec<SocketAddr>>,
    last_error: Mutex<Option<String>>,
    warm: Mutex<WarmSource>,
}

/// How many addresses that answered a metadata lookup [`MetadataProgress`] keeps.
pub const WARM_PEERS: usize = 64;
/// How many addresses in the middle of their handshake are dialled first too: the
/// latest, as a silent peer stays in it longest and would hold a dial for seconds.
const WARM_HANDSHAKES: usize = 8;
/// How many of the addresses a metadata lookup heard of [`MetadataProgress`] keeps.
const HEARD_OF: usize = 1024;

impl MetadataProgress {
    /// Peers connected so far (PEX-learned ones included).
    pub fn connected(&self) -> u32 {
        lock(&self.reachable).len() as u32
    }

    /// The latest peer that could not be connected to or failed its handshake, and why.
    pub fn last_error(&self) -> Option<String> {
        lock(&self.last_error).clone()
    }

    /// The peers found so far, as a source for the torrent, leaving none. The
    /// latest addresses whose handshake the end of the lookup cut short count as
    /// having answered, after those that finished it.
    pub fn take_warm(&self) -> WarmSource {
        let mut warm = std::mem::take(&mut *lock(&self.warm));
        let handshaking = std::mem::take(&mut *lock(&self.handshaking));
        for addr in handshaking.into_iter().rev().take(WARM_HANDSHAKES) {
            if !warm.seeds.contains(&addr) {
                warm.seeds.push(addr);
            }
        }
        warm.failed.retain(|addr| !warm.seeds.contains(addr));
        let sorted: HashSet<_> = warm.seeds.iter().chain(&warm.failed).copied().collect();
        lock(&warm.heard_of).retain(|addr| !sorted.contains(addr));
        warm
    }

    /// `addr` took our connection.
    fn connected_to(&self, addr: SocketAddr) {
        lock(&self.reachable).insert(addr);
        let mut handshaking = lock(&self.handshaking);
        if !handshaking.contains(&addr) {
            handshaking.push(addr);
        }
    }

    /// `addr` finished its handshake.
    fn reached(&self, addr: SocketAddr) {
        lock(&self.handshaking).retain(|a| *a != addr);
        let seeds = &mut lock(&self.warm).seeds;
        if seeds.len() < WARM_PEERS {
            seeds.push(addr);
        }
    }

    fn heard_of(&self, addr: SocketAddr) {
        let warm = lock(&self.warm);
        let mut heard_of = lock(&warm.heard_of);
        if heard_of.len() < HEARD_OF {
            heard_of.push(addr);
        }
    }

    fn dial_failed(&self, addr: SocketAddr, error: &DialError) {
        *lock(&self.last_error) = Some(format!("{addr}: {error}"));
        lock(&self.handshaking).retain(|a| *a != addr);
        let failed = &mut lock(&self.warm).failed;
        if failed.len() < HEARD_OF && !failed.contains(&addr) {
            failed.push(addr);
        }
    }
}

/// Failed tries of one address that keep a lookup going. Later ones are made only
/// while something else does.
const HOPEFUL_TRIES: u32 = 3;
/// How often a lookup looks for addresses whose backoff is over.
const RETRY_EVERY: Duration = Duration::from_millis(250);

/// Tokio's clock, which tests can pause, as the [`PeerBook`] takes it.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

type Dialled = Result<PeerConnection<BoxConn>, DialError>;

/// Whether we may not dial the address at all (the blocklist has it).
fn forbidden(error: &DialError) -> bool {
    matches!(error, DialError::Connect(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// The dials of a metadata lookup: fresh addresses first and with little patience,
/// like the torrent's own, then the failed ones again with the [`PeerBook`]'s
/// backoff. An address that answered is not dialled again.
struct Dials<'a, F> {
    progress: &'a MetadataProgress,
    inflight: Arc<Inflight>,
    candidates: BoxStream<'a, (SocketAddr, InflightGuard)>,
    dial: F,
    book: PeerBook,
    /// Dialling, or answered.
    taken: HashSet<SocketAddr>,
    dialing: FuturesUnordered<BoxFuture<'a, (SocketAddr, Dialled)>>,
    /// The failures of addresses that may still bring the lookup on, and the
    /// guards that keep it going for them.
    hopeful: HashMap<SocketAddr, (u32, InflightGuard)>,
}

impl<'a, F, D> Dials<'a, F>
where
    F: Fn(SocketAddr, Patience) -> D,
    D: Future<Output = Dialled> + Send + 'a,
{
    fn new(
        candidates: BoxStream<'a, (SocketAddr, InflightGuard)>,
        dial: F,
        progress: &'a MetadataProgress,
        inflight: Arc<Inflight>,
    ) -> Self {
        Self {
            progress,
            inflight,
            candidates,
            dial,
            book: PeerBook::new(MAX_DISCOVERY_PEERS),
            taken: HashSet::new(),
            dialing: FuturesUnordered::new(),
            hopeful: HashMap::new(),
        }
    }

    fn fill(&mut self) {
        let room = DIAL_CONCURRENCY.saturating_sub(self.dialing.len());
        if room == 0 || self.book.len() == self.taken.len() {
            return;
        }
        let mut due = self.book.candidates(now());
        due.retain(|addr| !self.taken.contains(addr));
        for addr in due.into_iter().take(room) {
            let patience = if self.book.untried(addr) {
                Patience::Probe
            } else {
                Patience::Full
            };
            self.taken.insert(addr);
            let dial = (self.dial)(addr, patience);
            self.dialing.push(dial.map(move |c| (addr, c)).boxed());
        }
    }

    fn failed(&mut self, addr: SocketAddr, error: &DialError) {
        self.progress.dial_failed(addr, error);
        if forbidden(error) {
            // It stays taken: never dialled again.
            self.hopeful.remove(&addr);
            return;
        }
        self.taken.remove(&addr);
        self.book.record_failure(addr, now());
        if let Some((failures, _)) = self.hopeful.get_mut(&addr) {
            *failures += 1;
            if *failures >= HOPEFUL_TRIES {
                self.hopeful.remove(&addr);
            }
        }
    }

    /// The next peer that answered; `None` once nothing can bring another.
    async fn next(&mut self) -> Option<(PeerConnection<BoxConn>, (SocketAddr, InflightGuard))> {
        loop {
            self.fill();
            let resting = self.book.len() > self.taken.len();
            tokio::select! {
                       candidate = self.candidates.next() => {
                           let (addr, guard) = candidate?;
                           let addr = normalize(addr);
                           // A full book takes no more, so it never drops an address.
                           if self.book.len() < MAX_DISCOVERY_PEERS && self.book.add(addr) {
                               self.progress.heard_of(addr);
                               self.hopeful.insert(addr, (0, guard));
                           }
                       }
                       Some((addr, dialled)) = self.dialing.next() => match dialled {
                Ok(connection) => {
                    self.progress.reached(addr);
                    let guard = match self.hopeful.remove(&addr) {
                        Some((_, guard)) => guard,
                        None => self.inflight.enter(),
                    };
                    return Some((connection, (addr, guard)));
                }
                Err(error) => self.failed(addr, &error),
            },
            () = tokio::time::sleep(RETRY_EVERY), if resting => {}
                   }
        }
    }
}

pub async fn resolve_metadata(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
    dialer: &Dialer,
    timeout: Duration,
) -> Result<Vec<u8>, MetadataError> {
    let progress = MetadataProgress::default();
    resolve_metadata_with_progress(info_hash, context, sources, dialer, timeout, &progress).await
}

/// [`resolve_metadata`], recording connections and dial failures in `progress`.
pub async fn resolve_metadata_with_progress(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
    dialer: &Dialer,
    timeout: Duration,
    progress: &MetadataProgress,
) -> Result<Vec<u8>, MetadataError> {
    if sources.is_empty() {
        return Err(MetadataError::NoPeers);
    }
    let handshake = Handshake::new(
        info_hash,
        context.peer_id,
        Capabilities {
            extended: true,
            ..Capabilities::default()
        },
    );
    let inflight = Arc::new(Inflight::default());
    // Peers learned over PEX may be local only when the user configured a source.
    let local_ok = sources.iter().any(|s| s.configured());
    let external = {
        let entered = inflight.clone();
        let finished = inflight.clone();
        start_all(info_hash, context, sources)
            .map(move |(addr, _)| (addr, entered.enter()))
            .chain(
                stream::once(async move { finished.finish_external() })
                    .filter_map(|()| future::ready(None)),
            )
    };
    // PEX candidates carry a guard from the moment they are queued, so a session that
    // reports peers and then closes cannot end discovery before they are dialed.
    let (pex, pex_queue) = mpsc::channel::<(SocketAddr, InflightGuard)>(PEX_QUEUE);
    let learned = {
        let idle = inflight.clone();
        stream::unfold(pex_queue, |mut queue| async move {
            queue.recv().await.map(|item| (item, queue))
        })
        .take_until(async move { idle.idle().await })
    };
    let mut first_address = true;
    let candidates = stream::select(external, learned).inspect(move |_| {
        if std::mem::take(&mut first_address) {
            tracing::debug!(target: "seedpipe::metadata_timing", stage = "first_peer_address");
        }
    });
    let handshake = &handshake;
    // The handshake is part of the dial, so a peer that never finishes it does
    // not hold one of the few metadata sessions.
    let dial = move |addr, patience| async move {
        // With encryption required, a peer that refuses it is no use.
        let refusable = dialer.encryption() == Encryption::Require;
        let step = |step| {
            if !refusable || step != DialStep::Connected {
                progress.connected_to(addr);
            }
        };
        dialer.open_peer(addr, handshake, patience, &step).await
    };
    let dials = Dials::new(candidates.boxed(), dial, progress, inflight.clone());
    let mut first_connection = true;
    let connections = stream::unfold(dials, |mut dials| async move {
        dials.next().await.map(|connected| (connected, dials))
    })
    .inspect(move |(_, (addr, _))| {
        if std::mem::take(&mut first_connection) {
            tracing::debug!(target: "seedpipe::metadata_timing", stage = "first_connection");
        }
        tracing::trace!(target: "seedpipe::metadata_timing", stage = "peer_connected", %addr);
    });
    let reporter = inflight.clone();
    let (info, kept) = fetch_metadata_with_pex(info_hash, connections, timeout, move |addr| {
        if !local_ok && is_local(addr.ip()) {
            return;
        }
        // A full queue drops the candidate; the session's guard keeps discovery open.
        let _ = pex.try_send((addr, reporter.enter()));
    })
    .await?;
    tracing::debug!(target: "seedpipe::metadata_timing", stage = "complete", kept = kept.len());
    let connected = kept
        .into_iter()
        .map(|(connection, (addr, _))| (addr, connection));
    lock(&lock(&progress.warm).connected).extend(connected);
    Ok(info)
}

/// A peer another peer named over PEX (BEP 11), as a dial candidate: IPv4-mapped
/// addresses unmapped, and `None` for an address no peer can be at, or for a
/// loopback or link-local one unless `local_ok` (the user configured a source;
/// see [`PeerSource::configured`]).
pub fn pex_candidate(addr: SocketAddr, local_ok: bool) -> Option<SocketAddr> {
    let addr = normalize(addr);
    (valid_peer(addr) && (local_ok || !is_local(addr.ip()))).then_some(addr)
}

fn normalize(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => v6
            .ip()
            .to_ipv4_mapped()
            .map_or(addr, |ip| (ip, v6.port()).into()),
        SocketAddr::V4(_) => addr,
    }
}

fn valid_peer(addr: SocketAddr) -> bool {
    addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_lookup_leaves_each_address_once_where_it_belongs() {
        let at = |port| SocketAddr::from(([198, 51, 100, 7], port));
        let refused = || DialError::Connect(std::io::ErrorKind::ConnectionRefused.into());
        let progress = MetadataProgress::default();
        for port in 1..=20 {
            progress.heard_of(at(port));
        }
        // 1 finished its handshake at the second try, 2 took the connection and hung
        // up, 3 refused twice, 4 was not dialled yet.
        progress.connected_to(at(1));
        progress.connected_to(at(2));
        for port in [1, 2, 3, 3] {
            progress.dial_failed(at(port), &refused());
        }
        progress.connected_to(at(1));
        progress.reached(at(1));
        // 10 to 20 were in the middle of it, 20 after a first try that failed.
        progress.dial_failed(at(20), &refused());
        for port in 10..=20 {
            progress.connected_to(at(port));
        }
        let warm = progress.take_warm();
        let latest = (13..=20).rev().map(at);
        assert_eq!(
            warm.seeds,
            [at(1)].into_iter().chain(latest).collect::<Vec<_>>()
        );
        assert_eq!(warm.failed, [at(2), at(3)]);
        let untried = (4..=12).map(at).collect::<Vec<_>>();
        assert_eq!(*lock(&warm.heard_of), untried);
        assert_eq!(progress.connected(), 13, "still counted");
        assert!(progress.take_warm().seeds.is_empty(), "taken once");
    }

    /// CORE-24 for PEX: a peer cannot point us at this host or its link unless
    /// the user configured a source.
    #[test]
    fn pex_candidates_are_vetted_like_discovered_ones() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            pex_candidate(at("[::ffff:198.51.100.7]:6881"), false),
            Some(at("198.51.100.7:6881"))
        );
        for local in [
            "127.0.0.1:6881",
            "[::1]:6881",
            "169.254.1.1:6881",
            "[fe80::1]:6881",
        ] {
            assert_eq!(pex_candidate(at(local), false), None, "{local}");
            assert!(pex_candidate(at(local), true).is_some(), "{local}");
        }
        for invalid in ["198.51.100.7:0", "0.0.0.0:6881", "224.0.0.1:6881"] {
            assert_eq!(pex_candidate(at(invalid), true), None, "{invalid}");
        }
    }
}
