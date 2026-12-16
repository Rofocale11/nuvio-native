use std::{
    collections::{HashSet, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures::{
    StreamExt,
    future::{self, BoxFuture},
    stream::{self, BoxStream},
};
use librqbit_dht::{Dht, DhtBuilder, DhtConfig};
use librqbit_tracker_comms::{
    TorrentStatsProvider, TrackerComms, TrackerCommsStats, TrackerCommsStatsState, UdpTrackerClient,
};
use seedpipe_wire::{BindDevice, Id20};
use tokio::{
    net::UdpSocket,
    sync::{Notify, watch},
    time::{sleep, timeout},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

use crate::{PeerSource, SourceCtx, Transfer, TransferStats};

pub struct DhtSource {
    addr: SocketAddr,
    current: watch::Receiver<Option<Dht>>,
    guard: Arc<DropGuard>,
    rebootstrap: Arc<Notify>,
}

/// A DHT node: its id and address.
pub type DhtNode = (Id20, SocketAddr);

/// Saved nodes per address family: enough to start lookups at once (the
/// routing table keeps 8 per bucket), and at most about 15 KiB.
const SAVED_NODES: usize = 256;
/// Format tag of [`DhtNodes::encode`].
const NODES_V1: &[u8; 4] = b"SPD1";

/// What a DHT keeps across restarts (BEP 5 asks for a stable node id): its node
/// id and the nodes of its routing tables, so the next start has a populated
/// table before the bootstrap routers answer, or when they cannot be reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DhtNodes {
    pub id: Id20,
    pub nodes: Vec<DhtNode>,
}

impl DhtNodes {
    /// Tag, node id, then each node: 4 or 6, its id, IP and port.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.nodes.len() * 39);
        out.extend_from_slice(NODES_V1);
        out.extend_from_slice(&self.id.0);
        for (id, addr) in &self.nodes {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    out.push(4);
                    out.extend_from_slice(&id.0);
                    out.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    out.push(6);
                    out.extend_from_slice(&id.0);
                    out.extend_from_slice(&ip.octets());
                }
            }
            out.extend_from_slice(&addr.port().to_be_bytes());
        }
        out
    }

    /// `None` for anything that is not [`Self::encode`] output; a truncated
    /// tail is dropped, and at most [`SAVED_NODES`] per family are kept.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(NODES_V1)?;
        let (id, mut rest) = rest.split_first_chunk::<20>()?;
        let mut nodes = Vec::new();
        let (mut v4, mut v6) = (0, 0);
        while let Some((&kind, tail)) = rest.split_first() {
            let ip_len = match kind {
                4 => 4,
                6 => 16,
                _ => break,
            };
            let Some((node, tail)) = tail.split_at_checked(20 + ip_len + 2) else {
                break;
            };
            rest = tail;
            let (node_id, node) = node.split_at(20);
            let ip = if ip_len == 4 {
                let mut b = [0; 4];
                b.copy_from_slice(&node[..4]);
                IpAddr::V4(Ipv4Addr::from(b))
            } else {
                let mut b = [0; 16];
                b.copy_from_slice(&node[..16]);
                IpAddr::V6(Ipv6Addr::from(b))
            };
            let count = if ip.is_ipv4() { &mut v4 } else { &mut v6 };
            if *count == SAVED_NODES {
                continue;
            }
            *count += 1;
            let port = u16::from_be_bytes([node[ip_len], node[ip_len + 1]]);
            let mut nid = [0; 20];
            nid.copy_from_slice(node_id);
            nodes.push((Id20::new(nid), SocketAddr::new(ip, port)));
        }
        Some(Self {
            id: Id20::new(*id),
            nodes,
        })
    }
}

impl DhtSource {
    pub async fn bind(
        addr: SocketAddr,
        peer_id: Id20,
        bootstrap: Option<Vec<String>>,
    ) -> librqbit_dht::Result<Self> {
        Self::bind_with(
            addr,
            DhtNodes {
                id: peer_id,
                nodes: Vec::new(),
            },
            bootstrap,
        )
        .await
    }

    /// Bind with the node id and routing table nodes a previous run saved
    /// ([`Self::nodes`]). Bootstrapping from the routers still runs.
    pub async fn bind_with(
        addr: SocketAddr,
        saved: DhtNodes,
        bootstrap: Option<Vec<String>>,
    ) -> librqbit_dht::Result<Self> {
        Self::bind_on(addr, saved, bootstrap, None).await
    }

    /// As [`bind_with`](Self::bind_with), sending and receiving only through
    /// `device` (rebinds too).
    pub async fn bind_on(
        addr: SocketAddr,
        saved: DhtNodes,
        bootstrap: Option<Vec<String>>,
        device: Option<BindDevice>,
    ) -> librqbit_dht::Result<Self> {
        let peer_id = saved.id;
        let dht = bind_dht(
            addr,
            peer_id,
            bootstrap.clone(),
            &saved.nodes,
            device.as_ref(),
        )
        .await?;
        let addr = dht.listen_addr();
        let (updates, current) = watch::channel(Some(dht.clone()));
        let stop = CancellationToken::new();
        let guard = Arc::new(stop.clone().drop_guard());
        let shutdown = dht.cancellation_token().clone().drop_guard();
        let rebootstrap = Arc::new(Notify::new());
        let force = rebootstrap.clone();
        tokio::spawn(async move {
            stop.run_until_cancelled(supervise_dht(
                dht, peer_id, bootstrap, device, updates, shutdown, force,
            ))
            .await;
        });
        Ok(Self {
            addr,
            current,
            guard,
            rebootstrap,
        })
    }

    /// The node id and up to [`SAVED_NODES`] nodes per family from the routing
    /// tables, to save; `None` while rebinding. Two short read locks.
    pub fn nodes(&self) -> Option<DhtNodes> {
        let dht = self.current.borrow().clone()?;
        Some(snapshot(&dht))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn rebootstrap(&self) {
        self.rebootstrap.notify_one();
    }

    /// Nodes in the routing tables (IPv4 + IPv6), 0 while rebinding. Takes two
    /// short read locks; never waits on the network.
    pub fn routing_nodes(&self) -> usize {
        let dht = self.current.borrow().clone();
        dht.map_or(0, |dht| {
            dht.with_routing_tables(|v4, v6| v4.len() + v6.len())
        })
    }
}

impl PeerSource for DhtSource {
    fn origin(&self) -> crate::Origin {
        crate::Origin::Dht
    }

    fn start(&self, info_hash: Id20, context: SourceCtx) -> BoxStream<'static, SocketAddr> {
        let guard = self.guard.clone();
        // Announce our listening port so other peers can find us; the stream is recreated
        // after a rebind, which re-announces.
        let announce = (context.port != 0).then_some(context.port);
        stream::unfold(
            (None, self.current.clone()),
            move |(mut peers, mut state)| async move {
                loop {
                    if let Some(peers_stream) = &mut peers {
                        tokio::select! {
                            biased;
                            changed = state.changed() => {
                                changed.ok()?;
                                peers = None;
                            }
                            addr = futures::StreamExt::next(peers_stream) => {
                                if let Some(addr) = addr {
                                    return Some((addr, (peers, state)));
                                }
                                state.changed().await.ok()?;
                                peers = None;
                            }
                        }
                    } else {
                        let dht = state.borrow_and_update().clone();
                        match dht {
                            Some(dht) => peers = Some(dht.get_peers(info_hash, announce)),
                            None => state.changed().await.ok()?,
                        }
                    }
                }
            },
        )
        .map(move |addr| {
            let _ = &guard;
            addr
        })
        .boxed()
    }
}

fn snapshot(dht: &Dht) -> DhtNodes {
    dht.with_routing_tables(|v4, v6| DhtNodes {
        id: v4.id(),
        nodes: v4
            .iter()
            .take(SAVED_NODES)
            .chain(v6.iter().take(SAVED_NODES))
            .map(|n| (n.id(), n.addr()))
            .collect(),
    })
}

/// Bind a DHT whose routing tables start with `nodes` (unverified: the DHT pings
/// them and drops those that do not answer).
async fn bind_dht(
    addr: SocketAddr,
    peer_id: Id20,
    bootstrap: Option<Vec<String>>,
    nodes: &[DhtNode],
    device: Option<&BindDevice>,
) -> librqbit_dht::Result<Dht> {
    let mut config = DhtConfig {
        peer_id: Some(peer_id),
        bootstrap_addrs: bootstrap,
        listen_addr: Some(addr),
        bind_device: device,
        ..DhtConfig::default()
    };
    if !nodes.is_empty() {
        config.routing_table = empty_table(peer_id);
        config.routing_table_v6 = empty_table(peer_id);
        for &(id, addr) in nodes {
            let table = if addr.is_ipv4() {
                config.routing_table.as_mut()
            } else {
                config.routing_table_v6.as_mut()
            };
            if let Some(table) = table {
                table.add_node(id, addr);
            }
        }
    }
    DhtBuilder::with_config(config).await
}

/// An empty routing table for `id`. The DHT crate does not export the type, but
/// it deserializes; this is the serialized form of its `RoutingTable::new(id,
/// None)` (one leaf over the whole id space, 512 nodes at most). `None`, and a
/// cold start, if that form ever changes (a test pins it).
fn empty_table<T: serde::de::DeserializeOwned>(id: Id20) -> Option<T> {
    let json = format!(
        concat!(
            r#"{{"id":"{}","size":0,"buckets":{{"data":[{{"bits":160,"start":"{}","#,
            r#""end_inclusive":"{}","data":{{"Leaf":{{"nodes":[]}}}}}}],"size":0,"max_size":512}}}}"#
        ),
        id.as_string(),
        "0".repeat(40),
        "f".repeat(40),
    );
    serde_json::from_str(&json)
        .inspect_err(|error| tracing::warn!(%error, "cannot seed the DHT routing table"))
        .ok()
}

async fn supervise_dht(
    mut dht: Dht,
    peer_id: Id20,
    bootstrap: Option<Vec<String>>,
    device: Option<BindDevice>,
    updates: watch::Sender<Option<Dht>>,
    mut shutdown: DropGuard,
    force: Arc<Notify>,
) {
    let addr = dht.listen_addr();
    loop {
        tokio::select! {
            () = force.notified() => tracing::debug!(%addr, "restarting DHT after network change"),
            () = sleep(Duration::from_secs(5)) => {
                if dht_alive(addr).await || dht_alive(addr).await {
                    continue;
                }
                tracing::warn!(%addr, "DHT worker stopped answering local probes");
            }
        }
        // The nodes are still the swarm's after a network change: keep them.
        let saved = snapshot(&dht);
        updates.send_replace(None);
        drop(shutdown);
        let mut delay = Duration::from_millis(100);
        loop {
            sleep(delay).await;
            match bind_dht(
                addr,
                peer_id,
                bootstrap.clone(),
                &saved.nodes,
                device.as_ref(),
            )
            .await
            {
                Ok(rebound) => {
                    dht = rebound;
                    shutdown = dht.cancellation_token().clone().drop_guard();
                    updates.send_replace(Some(dht.clone()));
                    break;
                }
                Err(error) => tracing::warn!(%addr, %error, "DHT socket rebind failed"),
            }
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }
}

// The leaf crate spawns its worker internally. A local KRPC ping checks that the
// worker can still receive and send datagrams through the socket it owns.
async fn dht_alive(mut addr: SocketAddr) -> bool {
    let loopback = match addr {
        SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
        SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
    };
    if addr.ip().is_unspecified() {
        addr.set_ip(loopback);
    }
    timeout(Duration::from_secs(1), async {
        let bind: SocketAddr = match addr {
            SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(addr).await?;
        socket
            .send(b"d1:ad2:id20:seedpipe-healthchecke1:q4:ping1:t2:sP1:y1:qe")
            .await?;
        let mut response = [0; 512];
        let n = socket.recv(&mut response).await?;
        io::Result::Ok(response[..n].windows(7).any(|part| part == b"1:t2:sP"))
    })
    .await
    .is_ok_and(|answer| answer.unwrap_or(false))
}

/// Peers from a torrent's trackers (HTTP and UDP).
///
/// One announcer per torrent runs while anything listens and for [`LINGER`]
/// after: discovery restarts (a starving stream pokes them about every 30 s)
/// join it rather than re-announce, so the trackers' own intervals hold, and
/// start with the peers it already learned ([`PeerLog`]). Only a starving
/// stream asks them in between, ever more rarely ([`Asks`]). The announces report
/// what the torrent transferred ([`SourceCtx::stats`]); each tracker's first
/// says `started`, and the swarm is left with `stopped` when the announcer
/// lingers out or the torrent stops ([`PeerSource::stop`]). Without a listening
/// port the announces still go out, with port 0, to learn peers.
///
/// Only a tracker on this host or its link may name loopback or link-local peers
/// (CORE-24): any other tracker's are dropped, whatever else the torrent lists.
pub struct TrackerSource {
    /// The HTTP(S) and UDP trackers; other schemes are not supported.
    urls: HashSet<Url>,
    clients: TrackerClients,
    cancel: CancellationToken,
    guard: Arc<DropGuard>,
    /// A tracker URL names this host or its link: its peers may too.
    local: bool,
    /// Send `stopped` without keeping [`PeerSource::stop`] waiting.
    background: bool,
    announcer: Arc<Mutex<Option<Announcer>>>,
}

/// The running announcer of a [`TrackerSource`].
struct Announcer {
    info_hash: Id20,
    peers: Arc<PeerLog>,
    /// Ends it without a `stopped` announce: whoever cancels it sends that.
    stop: CancellationToken,
    context: SourceCtx,
    asks: Asks,
}

/// When a starving stream may ask the trackers again ahead of their interval
/// ([`PeerSource::refresh`]): first [`ASK_AGAIN`] after the announcer started,
/// then after twice as long each time, up to [`ASK_AGAIN_MAX`]. A new stall gets
/// the peers that joined since, or the rest of a swarm larger than one answer,
/// and a torrent that keeps stalling does not hammer the trackers.
struct Asks {
    last: Instant,
    wait: Duration,
}

impl Asks {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            wait: ASK_AGAIN,
        }
    }

    /// Whether to ask at `now`; if so, the next time is further away.
    fn due(&mut self, now: Instant) -> bool {
        if now.duration_since(self.last) < self.wait {
            return false;
        }
        self.last = now;
        self.wait = (self.wait * 2).min(ASK_AGAIN_MAX);
        true
    }
}

/// See [`Asks`].
const ASK_AGAIN: Duration = Duration::from_secs(60);
const ASK_AGAIN_MAX: Duration = Duration::from_secs(600);
/// How long an HTTP tracker has to answer (DNS, TLS and the answer together). A
/// slow one costs nothing meanwhile: each tracker is asked by its own task.
const TRACKER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an extra ask listens. Within it the client asks each tracker once:
/// it retries a failed HTTP announce after 10 s at the earliest, and a UDP one
/// after 60 s.
const ASK_FOR: Duration = TRACKER_TIMEOUT;

/// An announcer nothing listens to (the torrent sleeps) leaves the swarm this
/// long after: a torrent that wakes sooner keeps its tracker session.
const LINGER: Duration = Duration::from_secs(60);
/// How long a `stopped` announce may take.
const STOP_WAIT: Duration = Duration::from_millis(1500);
/// The distinct peers an announcer keeps for its listeners (about 40 KiB).
const PEER_LOG: usize = 512;
/// A UDP tracker's first round: requests within it say `started`. A dual-stack
/// tracker is asked over IPv4 and IPv6 at once; its next round follows the
/// tracker's interval, at least 5 s later.
const FIRST_ROUND: Duration = Duration::from_secs(2);

/// The HTTP client and UDP tracker socket announces go out on, shared by every
/// torrent's [`TrackerSource`] (CORE-13): one connection pool, TLS
/// configuration, socket and receive task for the process instead of one each
/// per torrent. Cheap to clone; the UDP task stops with the last clone.
#[derive(Clone)]
pub struct TrackerClients(Arc<SharedClients>);

struct SharedClients {
    http: reqwest::Client,
    udp: UdpTrackerClient,
    /// UDP trackers are asked at all: not behind a SOCKS5 proxy without a
    /// device to carry them.
    udp_trackers: bool,
    _stop: DropGuard,
}

/// How tracker traffic leaves this host (the `proxy` feature): as `egress`
/// says for HTTP(S) trackers; UDP trackers only through `udp_device`, and not
/// at all without one (a SOCKS5 proxy carries no UDP here).
#[cfg(feature = "proxy")]
#[derive(Clone)]
pub struct TrackerEgress {
    pub egress: seedpipe_wire::Egress,
    pub udp_device: Option<BindDevice>,
}

impl TrackerClients {
    pub async fn new() -> io::Result<Self> {
        Self::build(crate::http_client(), true, None).await
    }

    /// As [`new`](Self::new), with every announce leaving as `via` says, or
    /// not at all.
    #[cfg(feature = "proxy")]
    pub async fn new_via(via: &TrackerEgress) -> io::Result<Self> {
        let http = crate::http_client_via(&via.egress)?;
        let udp = via.udp_device.is_some();
        if !udp {
            tracing::debug!(egress = %via.egress, "UDP trackers skipped: nothing to carry them");
        }
        Self::build(http, udp, via.udp_device.as_ref()).await
    }

    async fn build(
        http: reqwest::ClientBuilder,
        udp_trackers: bool,
        udp_device: Option<&BindDevice>,
    ) -> io::Result<Self> {
        let http = http
            .timeout(TRACKER_TIMEOUT)
            .build()
            .map_err(io::Error::other)?;
        let stop = CancellationToken::new();
        let udp = UdpTrackerClient::new(stop.clone(), udp_device)
            .await
            .map_err(io::Error::other)?;
        Ok(Self(Arc::new(SharedClients {
            http,
            udp,
            udp_trackers,
            _stop: stop.drop_guard(),
        })))
    }

    /// Whether UDP trackers are asked through these clients.
    pub fn udp_trackers(&self) -> bool {
        self.0.udp_trackers
    }

    /// Holders of these clients (the owner and each source using them).
    pub fn users(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl TrackerSource {
    /// A source with clients of its own.
    pub async fn new(urls: impl IntoIterator<Item = Url>) -> io::Result<Self> {
        Ok(Self::with_clients(urls, TrackerClients::new().await?))
    }

    /// As [`new`](Self::new), with every announce leaving as `via` says, or
    /// not at all.
    #[cfg(feature = "proxy")]
    pub async fn new_via(
        urls: impl IntoIterator<Item = Url>,
        via: &TrackerEgress,
    ) -> io::Result<Self> {
        Ok(Self::with_clients(
            urls,
            TrackerClients::new_via(via).await?,
        ))
    }

    /// A source announcing through shared `clients`.
    pub fn with_clients(urls: impl IntoIterator<Item = Url>, clients: TrackerClients) -> Self {
        let cancel = CancellationToken::new();
        let guard = Arc::new(cancel.clone().drop_guard());
        let udp_trackers = clients.0.udp_trackers;
        let urls: HashSet<Url> = urls
            .into_iter()
            .filter(|u| match u.scheme() {
                "http" | "https" => true,
                "udp" => udp_trackers,
                _ => false,
            })
            .collect();
        let local = urls.iter().any(local_url);
        Self {
            urls,
            clients,
            cancel,
            guard,
            local,
            background: false,
            announcer: Arc::default(),
        }
    }

    /// Leave the swarm in the background: a torrent that stops does not wait
    /// for these trackers to hear it.
    #[must_use]
    pub fn in_background(mut self) -> Self {
        self.background = true;
        self
    }

    fn clients(&self) -> Clients {
        Clients {
            urls: self.urls.clone(),
            http: self.clients.0.http.clone(),
            udp: self.clients.0.udp.clone(),
            _shared: self.clients.clone(),
        }
    }
}

/// Whether `url`'s host is this host or on its link.
fn local_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => crate::is_local(ip.into()),
        Some(url::Host::Ipv6(ip)) => crate::is_local(ip.into()),
        // udp:// is not a special scheme: its IPv4 hosts parse as names.
        Some(url::Host::Domain(name)) => {
            name.eq_ignore_ascii_case("localhost") || name.parse().is_ok_and(crate::is_local)
        }
        None => false,
    }
}

#[derive(Clone)]
struct Clients {
    urls: HashSet<Url>,
    http: reqwest::Client,
    udp: UdpTrackerClient,
    /// Keeps the UDP receive task running while an announcer (or its `stopped`
    /// announce) outlives the source.
    _shared: TrackerClients,
}

/// What one tracker's announces report: the torrent's transfer, and for a UDP
/// tracker `started` in its first round (the HTTP client adds it itself).
struct Announcing {
    stats: Option<Arc<dyn TransferStats>>,
    /// Say `started` in the first round.
    udp: bool,
    /// When the tracker's first request went out.
    first: OnceLock<Instant>,
}

impl TorrentStatsProvider for Announcing {
    fn get(&self) -> TrackerCommsStats {
        let starting = self.udp && self.first.get_or_init(Instant::now).elapsed() < FIRST_ROUND;
        let state = if starting {
            TrackerCommsStatsState::Initializing
        } else {
            TrackerCommsStatsState::None
        };
        comms_stats(self.stats.as_deref(), state)
    }
}

/// A `stopped` announce (UDP; HTTP ones are sent by [`stop_http`]).
struct Stopping {
    uploaded: u64,
    downloaded: u64,
    total: u64,
}

impl TorrentStatsProvider for Stopping {
    fn get(&self) -> TrackerCommsStats {
        TrackerCommsStats {
            uploaded_bytes: self.uploaded,
            downloaded_bytes: self.downloaded,
            total_bytes: self.total,
            torrent_state: TrackerCommsStatsState::Paused,
        }
    }
}

/// The client derives `left` as total minus downloaded: give it the total that
/// makes it ours. While the size is unknown (metadata being fetched), announce
/// one byte left.
fn comms_stats(
    stats: Option<&dyn TransferStats>,
    state: TrackerCommsStatsState,
) -> TrackerCommsStats {
    let t = stats.map_or(
        Transfer {
            left: 1,
            ..Transfer::default()
        },
        TransferStats::transfer,
    );
    TrackerCommsStats {
        uploaded_bytes: t.uploaded,
        downloaded_bytes: t.downloaded,
        total_bytes: t.downloaded.saturating_add(t.left),
        torrent_state: state,
    }
}

/// The peers an announcer learned, read by every listener at its own pace: one
/// that is slow (its dials are pending) loses none, and one that joins later
/// starts with them. Keeps the newest [`PEER_LOG`] distinct addresses; a listener
/// that falls further behind skips the oldest.
#[derive(Default)]
struct PeerLog {
    state: Mutex<LogState>,
    changed: Notify,
}

#[derive(Default)]
struct LogState {
    addrs: VecDeque<SocketAddr>,
    known: HashSet<SocketAddr>,
    /// The position of `addrs[0]` among every address logged.
    base: usize,
    listeners: usize,
    closed: bool,
}

impl PeerLog {
    fn state(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, addr: SocketAddr) {
        {
            let mut s = self.state();
            if s.closed || !s.known.insert(addr) {
                return;
            }
            if s.addrs.len() == PEER_LOG
                && let Some(oldest) = s.addrs.pop_front()
            {
                s.known.remove(&oldest);
                s.base += 1;
            }
            s.addrs.push_back(addr);
        }
        self.changed.notify_waiters();
    }

    /// No more peers: listeners end once they have read the rest.
    fn close(&self) {
        self.state().closed = true;
        self.changed.notify_waiters();
    }

    fn listen(self: &Arc<Self>) -> Listener {
        let mut s = self.state();
        s.listeners += 1;
        Listener {
            log: self.clone(),
            next: s.base,
        }
    }

    fn listeners(&self) -> usize {
        self.state().listeners
    }

    /// Wait until nothing listens.
    async fn unheard(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.listeners() == 0 {
                return;
            }
            changed.await;
        }
    }
}

/// One reader of a [`PeerLog`].
struct Listener {
    log: Arc<PeerLog>,
    /// The position of the next address to read.
    next: usize,
}

impl Listener {
    async fn next(&mut self) -> Option<SocketAddr> {
        loop {
            let changed = self.log.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let s = self.log.state();
                self.next = self.next.max(s.base);
                if let Some(&addr) = s.addrs.get(self.next - s.base) {
                    self.next += 1;
                    return Some(addr);
                }
                if s.closed {
                    return None;
                }
            }
            changed.await;
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let last = {
            let mut s = self.log.state();
            s.listeners -= 1;
            s.listeners == 0
        };
        if last {
            self.log.changed.notify_waiters();
        }
    }
}

impl PeerSource for TrackerSource {
    fn origin(&self) -> crate::Origin {
        crate::Origin::Tracker
    }

    fn start(&self, info_hash: Id20, context: SourceCtx) -> BoxStream<'static, SocketAddr> {
        if self.urls.is_empty() {
            return stream::empty().boxed();
        }
        let listener = {
            let mut slot = self
                .announcer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let running = slot
                .as_ref()
                .filter(|a| a.info_hash == info_hash && !a.stop.is_cancelled());
            match running {
                Some(a) => a.peers.listen(),
                None => {
                    let peers = Arc::new(PeerLog::default());
                    let listener = peers.listen();
                    let stop = self.cancel.child_token();
                    *slot = Some(Announcer {
                        info_hash,
                        peers: peers.clone(),
                        stop: stop.clone(),
                        context: context.clone(),
                        asks: Asks::new(Instant::now()),
                    });
                    tokio::spawn(announce(
                        self.clients(),
                        info_hash,
                        context,
                        peers,
                        stop,
                        Arc::downgrade(&self.announcer),
                    ));
                    listener
                }
            }
        };
        let guard = self.guard.clone();
        stream::unfold(listener, |mut listener| async move {
            listener.next().await.map(|addr| (addr, listener))
        })
        .map(move |addr| {
            let _ = &guard;
            addr
        })
        .boxed()
    }

    fn local(&self) -> bool {
        self.local
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        let running = self
            .announcer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .filter(|a| !a.stop.is_cancelled());
        let Some(announcer) = running else {
            return Box::pin(future::ready(()));
        };
        announcer.stop.cancel();
        let leave = leave(self.clients(), announcer.info_hash, announcer.context);
        if self.background {
            tokio::spawn(leave);
            return Box::pin(future::ready(()));
        }
        Box::pin(leave)
    }

    /// End the running announcer without `stopped` (we are not leaving): the
    /// next start runs a new one, whose first announce comes from the new address.
    fn network_changed(&self) {
        let running = self
            .announcer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(announcer) = running {
            announcer.stop.cancel();
        }
    }

    /// Ask every tracker once more, when [`Asks`] allows it. The running
    /// announcer keeps its own schedule.
    fn refresh(&self) {
        let (info_hash, context, peers, stop) = {
            let mut slot = self
                .announcer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(a) = slot.as_mut().filter(|a| !a.stop.is_cancelled()) else {
                return;
            };
            if !a.asks.due(Instant::now()) {
                return;
            }
            (
                a.info_hash,
                a.context.clone(),
                a.peers.clone(),
                a.stop.clone(),
            )
        };
        tracing::debug!("a stream is starving: asking the trackers again");
        let clients = self.clients();
        tokio::spawn(async move {
            let mut found = feeds(&clients, info_hash, &context, false);
            let ask = async {
                while let Some(addr) = found.next().await {
                    peers.push(addr);
                }
            };
            let _ = stop.run_until_cancelled(timeout(ASK_FOR, ask)).await;
        });
    }
}

/// The peers `clients`' trackers name, announcing to each on its own schedule.
/// One client per tracker: each has its own first round, and only a local
/// tracker's peers may be local. `starting`: UDP trackers hear `started` in
/// their first round (the HTTP client always says it in its first announce).
fn feeds(
    clients: &Clients,
    info_hash: Id20,
    context: &SourceCtx,
    starting: bool,
) -> stream::SelectAll<BoxStream<'static, SocketAddr>> {
    stream::select_all(clients.urls.iter().filter_map(|url| {
        let feed = TrackerComms::start(
            info_hash,
            context.peer_id,
            HashSet::from([url.clone()]),
            Box::new(Announcing {
                stats: context.stats.clone(),
                udp: starting && url.scheme() == "udp",
                first: OnceLock::new(),
            }),
            None,
            context.port,
            clients.http.clone(),
            clients.udp.clone(),
        )?;
        Some(vetted(url, feed))
    }))
}

/// Announce `info_hash` to every tracker until stopped or nothing has listened
/// for [`LINGER`], and log the peers they return for the listeners.
async fn announce(
    clients: Clients,
    info_hash: Id20,
    context: SourceCtx,
    peers: Arc<PeerLog>,
    stop: CancellationToken,
    slot: std::sync::Weak<Mutex<Option<Announcer>>>,
) {
    let mut comms = feeds(&clients, info_hash, &context, true);
    let lingered = {
        let idle = async {
            loop {
                peers.unheard().await;
                sleep(LINGER).await;
                // Decided under the slot's lock, so a listener cannot join meanwhile.
                let Some(owner) = slot.upgrade() else { return };
                let _joining = owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if peers.listeners() == 0 {
                    stop.cancel();
                    return;
                }
            }
        };
        tokio::pin!(idle);
        loop {
            tokio::select! {
                biased;
                () = &mut idle => break true,
                () = stop.cancelled() => break false,
                addr = comms.next() => match addr {
                    Some(addr) => peers.push(addr),
                    None => break false,
                },
            }
        }
    };
    drop(comms);
    stop.cancel();
    if let Some(owner) = slot.upgrade() {
        let mut current = owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.as_ref().is_some_and(|a| a.stop.is_cancelled()) {
            *current = None;
        }
    }
    peers.close();
    if lingered {
        leave(clients, info_hash, context).await;
    }
}

/// `tracker`'s peers, without loopback and link-local ones unless the tracker
/// itself is on this host or its link.
fn vetted(tracker: &Url, peers: BoxStream<'static, SocketAddr>) -> BoxStream<'static, SocketAddr> {
    if local_url(tracker) {
        peers
    } else {
        peers
            .filter(|addr| future::ready(!crate::is_local(addr.ip())))
            .boxed()
    }
}

/// Tell every tracker we left the swarm (`stopped`), within [`STOP_WAIT`].
async fn leave(clients: Clients, info_hash: Id20, context: SourceCtx) {
    let stats = comms_stats(context.stats.as_deref(), TrackerCommsStatsState::Paused);
    let (udp, http): (HashSet<Url>, Vec<Url>) = (
        clients
            .urls
            .iter()
            .filter(|u| u.scheme() == "udp")
            .cloned()
            .collect(),
        clients
            .urls
            .iter()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .cloned()
            .collect(),
    );
    let http_all = futures::future::join_all(
        http.iter()
            .map(|url| stop_http(&clients.http, url, info_hash, &context, &stats)),
    );
    // One client per tracker, so the first answer does not cut the others off.
    let udp_all = futures::future::join_all(udp.into_iter().map(|url| async {
        // The client sends `stopped` for a Paused torrent; its answer (peers, if
        // any) ends the wait early.
        if let Some(mut comms) = TrackerComms::start(
            info_hash,
            context.peer_id,
            HashSet::from([url]),
            Box::new(Stopping {
                uploaded: stats.uploaded_bytes,
                downloaded: stats.downloaded_bytes,
                total: stats.total_bytes,
            }),
            None,
            context.port,
            clients.http.clone(),
            clients.udp.clone(),
        ) {
            let _ = comms.next().await;
        }
    }));
    let _ = timeout(STOP_WAIT, futures::future::join(http_all, udp_all)).await;
}

/// An HTTP `stopped` announce (the client library sends only `started`).
async fn stop_http(
    http: &reqwest::Client,
    url: &Url,
    info_hash: Id20,
    context: &SourceCtx,
    stats: &TrackerCommsStats,
) {
    let mut query = format!(
        "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&event=stopped",
        percent_encode(&info_hash.0),
        percent_encode(&context.peer_id.0),
        context.port,
        stats.uploaded_bytes,
        stats.downloaded_bytes,
        stats.get_left_to_download_bytes(),
    );
    let mut url = url.clone();
    if let Some(own) = url.query() {
        query.push('&');
        query.push_str(own);
    }
    url.set_query(Some(&query));
    if let Err(error) = http.get(url).send().await {
        tracing::debug!(%error, "stopped announce failed");
    }
}

/// Bytes as a query value: unreserved characters kept, the rest `%XX`.
fn percent_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// CORE-24: a torrent listing a tracker on this host does not let its other
    /// trackers name local peers.
    #[tokio::test]
    async fn only_a_local_tracker_may_name_local_peers() {
        let candidates = || {
            stream::iter(
                [
                    "127.0.0.1:6881",
                    "[::1]:6881",
                    "169.254.1.1:6881",
                    "[::ffff:127.0.0.1]:6881",
                    "198.51.100.7:6881",
                ]
                .map(|a| a.parse::<SocketAddr>().unwrap()),
            )
            .boxed()
        };
        let hostile: Url = "http://evil.example/announce".parse().unwrap();
        let on_host: Url = "udp://127.0.0.1:1".parse().unwrap();
        let kept: Vec<_> = vetted(&hostile, candidates()).collect().await;
        assert_eq!(kept, ["198.51.100.7:6881".parse::<SocketAddr>().unwrap()]);
        assert_eq!(
            vetted(&on_host, candidates())
                .collect::<Vec<_>>()
                .await
                .len(),
            5
        );

        // The source as a whole vouches for its candidates, but is no configured
        // source: PEX peers still may not name local addresses.
        let source = TrackerSource::new([on_host, hostile]).await.unwrap();
        assert!(source.local());
        assert!(!source.configured());
    }

    /// A starving stream asks the trackers again after a minute, then ever more
    /// rarely, however often it pokes.
    #[test]
    fn extra_asks_back_off() {
        let start = Instant::now();
        let mut asks = Asks::new(start);
        let asked: Vec<u64> = (0..3600)
            .step_by(30)
            .filter(|&s| asks.due(start + Duration::from_secs(s)))
            .collect();
        assert_eq!(asked, [60, 180, 420, 900, 1500, 2100, 2700, 3300]);
    }

    /// A UDP tracker that names one peer per announce and answers each request
    /// after `delay`; what it hears goes to `heard` as `(name, event)`.
    async fn udp_tracker(
        name: u8,
        delay: Duration,
        heard: tokio::sync::mpsc::UnboundedSender<(u8, u32)>,
    ) -> Url {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("udp://{}", socket.local_addr().unwrap());
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (_, from) = socket.recv_from(&mut buf).await.unwrap();
                sleep(delay).await;
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let mut out = action.to_be_bytes().to_vec();
                out.extend_from_slice(&buf[12..16]);
                if action == 0 {
                    out.extend_from_slice(&7u64.to_be_bytes());
                } else {
                    let event = u32::from_be_bytes(buf[80..84].try_into().unwrap());
                    let _ = heard.send((name, event));
                    for v in [1800u32, 0, 1] {
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    out.extend_from_slice(&[198, 51, 100, name, 0x1a, 0xe1]);
                }
                socket.send_to(&out, from).await.unwrap();
            }
        });
        url.parse().unwrap()
    }

    /// Every UDP tracker hears `stopped`, though a quicker one has already
    /// answered, and a background source does not keep the torrent waiting.
    #[tokio::test]
    async fn every_udp_tracker_hears_stopped() {
        for background in [false, true] {
            let (heard, mut events) = tokio::sync::mpsc::unbounded_channel();
            let quick = udp_tracker(1, Duration::ZERO, heard.clone()).await;
            let slow = udp_tracker(2, Duration::from_millis(200), heard).await;
            let mut source = TrackerSource::new([quick, slow]).await.unwrap();
            if background {
                source = source.in_background();
            }
            let context = SourceCtx {
                peer_id: Id20::new([4; 20]),
                port: 6881,
                stats: None,
            };
            let mut peers = source.start(Id20::new([9; 20]), context);
            let wait = Duration::from_secs(5);
            for _ in 0..2 {
                assert!(timeout(wait, peers.next()).await.unwrap().is_some());
                assert_eq!(timeout(wait, events.recv()).await.unwrap().unwrap().1, 2);
            }
            let began = Instant::now();
            source.stop().await;
            if background {
                assert!(began.elapsed() < Duration::from_millis(150));
            }
            let mut stopped = Vec::new();
            while stopped.len() < 2 {
                let (name, event) = timeout(wait, events.recv()).await.unwrap().unwrap();
                if event == 3 {
                    stopped.push(name);
                }
            }
            stopped.sort_unstable();
            assert_eq!(stopped, [1, 2], "background: {background}");
        }
    }

    /// A refresh asks a UDP tracker once more, not as `started`, and the stream
    /// already running hears the peers; another one right after asks nobody.
    #[tokio::test]
    async fn a_refresh_asks_the_trackers_once_more() {
        let tracker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url: Url = format!("udp://{}", tracker.local_addr().unwrap())
            .parse()
            .unwrap();
        let (heard, mut events) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut round = 0u8;
            loop {
                let (n, from) = tracker.recv_from(&mut buf).await.unwrap();
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let tid = &buf[12..16];
                let mut out = action.to_be_bytes().to_vec();
                out.extend_from_slice(tid);
                if action == 0 {
                    out.extend_from_slice(&7u64.to_be_bytes());
                } else {
                    assert!(n >= 84, "{n}");
                    heard
                        .send(u32::from_be_bytes(buf[80..84].try_into().unwrap()))
                        .unwrap();
                    round += 1;
                    // Interval, leechers, seeders, then a new peer each round.
                    for v in [1800u32, 0, 1] {
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    out.extend_from_slice(&[198, 51, 100, round, 0x1a, 0xe1]);
                }
                tracker.send_to(&out, from).await.unwrap();
            }
        });
        let source = TrackerSource::new([url]).await.unwrap();
        source.refresh();
        assert!(events.try_recv().is_err(), "nothing runs yet");
        let context = SourceCtx {
            peer_id: Id20::new([4; 20]),
            port: 6881,
            stats: None,
        };
        let mut peers = source.start(Id20::new([9; 20]), context);
        let wait = Duration::from_secs(5);
        let peer = |n: u8| SocketAddr::from(([198, 51, 100, n], 6881));
        assert_eq!(timeout(wait, peers.next()).await.unwrap(), Some(peer(1)));
        assert_eq!(events.recv().await, Some(2), "started");
        source.refresh();
        source.announcer.lock().unwrap().as_mut().unwrap().asks.wait = Duration::ZERO;
        source.refresh();
        assert_eq!(timeout(wait, peers.next()).await.unwrap(), Some(peer(2)));
        assert_eq!(events.recv().await, Some(0), "a plain announce");
        source.announcer.lock().unwrap().as_mut().unwrap().asks = Asks::new(Instant::now());
        source.refresh();
        assert!(
            timeout(Duration::from_millis(300), events.recv())
                .await
                .is_err(),
            "asked again too soon"
        );
    }

    #[tokio::test]
    async fn network_signal_rebootstraps_a_healthy_dht() {
        let addr = ([127, 0, 0, 1], 0).into();
        let bootstrap = UdpSocket::bind(addr).await.unwrap();
        let mut source = DhtSource::bind(
            addr,
            Id20::new([5; 20]),
            Some(vec![bootstrap.local_addr().unwrap().to_string()]),
        )
        .await
        .unwrap();
        let original = source.current.borrow_and_update().clone().unwrap();
        assert!(dht_alive(source.local_addr()).await);
        source.rebootstrap();
        timeout(Duration::from_secs(2), async {
            loop {
                source.current.changed().await.unwrap();
                let current = source.current.borrow_and_update().clone();
                if current.is_some_and(|dht| !Arc::ptr_eq(&dht, &original)) {
                    break;
                }
            }
            assert!(dht_alive(source.local_addr()).await);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dht_rebinds_and_answers_after_worker_stops() {
        let addr = ([127, 0, 0, 1], 0).into();
        // Reserve an unresponsive local bootstrap endpoint without using public routers.
        let bootstrap = UdpSocket::bind(addr).await.unwrap();
        let mut source = DhtSource::bind(
            addr,
            Id20::new([4; 20]),
            Some(vec![bootstrap.local_addr().unwrap().to_string()]),
        )
        .await
        .unwrap();
        assert!(dht_alive(source.local_addr()).await);
        let old = source.current.borrow_and_update().clone().unwrap();
        old.cancellation_token().cancel();
        timeout(Duration::from_secs(9), async {
            loop {
                source.current.changed().await.unwrap();
                let state = source.current.borrow_and_update().clone();
                if let Some(state) = state
                    && !Arc::ptr_eq(&state, &old)
                {
                    assert_eq!(source.local_addr(), state.listen_addr());
                    assert!(dht_alive(source.local_addr()).await);
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    fn saved_nodes(v4: u16, v6: u16) -> DhtNodes {
        let node = |i: u16| {
            let mut id = [0x5A; 20];
            id[..2].copy_from_slice(&i.to_be_bytes());
            Id20::new(id)
        };
        let mut nodes: Vec<DhtNode> = (0..v4)
            .map(|i| (node(i), SocketAddr::from(([127, 0, 0, 1], 20_000 + i))))
            .collect();
        nodes.extend(
            (0..v6).map(|i| (node(i), SocketAddr::from((Ipv6Addr::LOCALHOST, 30_000 + i)))),
        );
        DhtNodes {
            id: Id20::new([7; 20]),
            nodes,
        }
    }

    #[test]
    fn saved_nodes_round_trip_bounded() {
        let saved = saved_nodes(3, 2);
        let bytes = saved.encode();
        assert_eq!(DhtNodes::decode(&bytes), Some(saved.clone()));
        // A torn write keeps the whole nodes before the tear.
        let torn = DhtNodes::decode(&bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(torn.nodes, saved.nodes[..4]);
        assert_eq!(DhtNodes::decode(b"not saved nodes"), None);
        assert_eq!(DhtNodes::decode(&[]), None);
        let many = DhtNodes::decode(&saved_nodes(300, 300).encode()).unwrap();
        assert_eq!(many.nodes.len(), 2 * SAVED_NODES);
    }

    /// CORE-25: a DHT bound with saved nodes has a routing table at once, keeps
    /// the saved node id, and keeps its nodes across a rebind.
    #[tokio::test]
    async fn saved_nodes_seed_the_routing_table() {
        let addr = ([127, 0, 0, 1], 0).into();
        let bootstrap = UdpSocket::bind(addr).await.unwrap();
        let saved = saved_nodes(40, 0);
        let mut source = DhtSource::bind_with(
            addr,
            saved.clone(),
            Some(vec![bootstrap.local_addr().unwrap().to_string()]),
        )
        .await
        .unwrap();
        let seeded = source.routing_nodes();
        assert!(seeded >= 8, "{seeded} nodes");
        let now = source.nodes().unwrap();
        assert_eq!(now.id, saved.id);
        assert_eq!(now.nodes.len(), seeded);
        assert!(now.nodes.iter().all(|n| saved.nodes.contains(n)));

        let old = source.current.borrow_and_update().clone().unwrap();
        source.rebootstrap();
        timeout(Duration::from_secs(5), async {
            loop {
                source.current.changed().await.unwrap();
                let current = source.current.borrow_and_update().clone();
                if current.is_some_and(|dht| !Arc::ptr_eq(&dht, &old)) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(source.routing_nodes() >= 8, "nodes survive a rebind");
    }
}
