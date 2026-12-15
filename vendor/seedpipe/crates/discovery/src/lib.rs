//! Parallel peer discovery and magnet metadata retrieval.

#[cfg(feature = "blocklist")]
mod blocklist;
mod lsd;
mod magnet;
mod network;
mod peer_book;
mod tls;

use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::{
    StreamExt,
    future::{self, BoxFuture},
    stream::{self, BoxStream},
};
use seedpipe_wire::{
    Capabilities, DialError, DialStep, Dialer, Encryption, Handshake, Id20, MetadataError,
    Patience, fetch_metadata_with_pex,
};
use tokio::sync::{Notify, broadcast, mpsc};

#[cfg(feature = "blocklist")]
pub use blocklist::{Blocklist, ParseReport};
pub use lsd::LsdSource;
pub use magnet::parse_magnet;
#[cfg(feature = "proxy")]
pub use network::TrackerEgress;
pub use network::{DhtNode, DhtNodes, DhtSource, TrackerClients, TrackerSource};
pub use peer_book::PeerBook;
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

/// Addresses that answered the metadata lookup a moment ago, handed to the
/// torrent as [`PeerSource::seeds`] so they are dialled first. Discovered, not
/// configured: local filtering stays as it is. Its stream is empty: the seeds
/// are not discovered again on every restart of discovery.
pub struct WarmSource(Vec<SocketAddr>);

impl WarmSource {
    pub fn new(peers: Vec<SocketAddr>) -> Self {
        Self(peers)
    }
}

impl PeerSource for WarmSource {
    fn start(&self, _: Id20, _: SourceCtx) -> BoxStream<'static, SocketAddr> {
        stream::empty().boxed()
    }

    fn seeds(&self) -> &[SocketAddr] {
        &self.0
    }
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
}

pub fn discover(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
) -> BoxStream<'static, SocketAddr> {
    dedup(
        start_all(info_hash, context, sources)
            .map(|addr| (addr, ()))
            .boxed(),
    )
    .map(|(addr, ())| addr)
    .boxed()
}

fn start_all(
    info_hash: Id20,
    context: SourceCtx,
    sources: &[Arc<dyn PeerSource>],
) -> BoxStream<'static, SocketAddr> {
    stream::select_all(sources.iter().map(|source| {
        let candidates = contained(source.as_ref(), info_hash, context.clone());
        if source.local() {
            candidates
        } else {
            candidates
                .filter(|addr| future::ready(!is_local(addr.ip())))
                .boxed()
        }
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

/// Normalize, filter and deduplicate candidates; dropped duplicates drop their payload.
fn dedup<T: Send + 'static>(
    candidates: BoxStream<'static, (SocketAddr, T)>,
) -> BoxStream<'static, (SocketAddr, T)> {
    let mut seen = HashSet::new();
    candidates
        .filter_map(move |(addr, payload)| {
            let addr = normalize(addr);
            future::ready((valid_peer(addr) && seen.insert(addr)).then_some((addr, payload)))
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
/// lookup while it runs.
#[derive(Debug, Default)]
pub struct MetadataProgress {
    connected: AtomicU32,
    last_error: Mutex<Option<String>>,
    /// Addresses that answered, at most [`WARM_PEERS`]: the torrent dials them first.
    reached: Mutex<Vec<SocketAddr>>,
}

/// How many addresses that answered a metadata lookup [`MetadataProgress`] keeps.
pub const WARM_PEERS: usize = 64;

impl MetadataProgress {
    /// Peers connected so far (PEX-learned ones included).
    pub fn connected(&self) -> u32 {
        self.connected.load(Ordering::Relaxed)
    }

    /// The latest peer that could not be connected to or failed its handshake, and why.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The addresses that answered so far, at most [`WARM_PEERS`], leaving none.
    pub fn take_reached(&self) -> Vec<SocketAddr> {
        std::mem::take(
            &mut *self
                .reached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn reached(&self, addr: SocketAddr) {
        let mut reached = self
            .reached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reached.len() < WARM_PEERS {
            reached.push(addr);
        }
    }

    fn dial_failed(&self, addr: SocketAddr, error: &DialError) {
        *self
            .last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(format!("{addr}: {error}"));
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
            .map(move |addr| (addr, entered.enter()))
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
    let mut first_connection = true;
    let connections = dedup(stream::select(external, learned).boxed())
        .map(|(addr, guard)| {
            if std::mem::take(&mut first_address) {
                tracing::debug!(target: "seedpipe::metadata_timing", stage = "first_peer_address");
            }
            async move {
                // The handshake is part of the dial, so a peer that never
                // finishes it does not hold one of the few metadata sessions.
                let answered = AtomicBool::new(false);
                // With encryption required, a peer that refuses it is no use.
                let refusable = dialer.encryption() == Encryption::Require;
                let step = |step| {
                    if refusable && step == DialStep::Connected {
                        return;
                    }
                    if !answered.swap(true, Ordering::Relaxed) {
                        progress.connected.fetch_add(1, Ordering::Relaxed);
                        progress.reached(addr);
                    }
                };
                let connection = dialer
                    .open_peer(addr, &handshake, Patience::Full, &step)
                    .await
                    .inspect_err(|error| progress.dial_failed(addr, error))
                    .ok()?;
                // The guard keeps discovery open while the session runs.
                Some((addr, (connection, guard)))
            }
        })
        .buffer_unordered(DIAL_CONCURRENCY)
        .filter_map(future::ready)
        .map(|(addr, connection)| {
            if std::mem::take(&mut first_connection) {
                tracing::debug!(target: "seedpipe::metadata_timing", stage = "first_connection");
            }
            tracing::trace!(target: "seedpipe::metadata_timing", stage = "peer_connected", %addr);
            connection
        });
    let reporter = inflight.clone();
    fetch_metadata_with_pex(info_hash, connections, timeout, move |addr| {
        if !local_ok && is_local(addr.ip()) {
            return;
        }
        // A full queue drops the candidate; the session's guard keeps discovery open.
        let _ = pex.try_send((addr, reporter.enter()));
    })
    .await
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
