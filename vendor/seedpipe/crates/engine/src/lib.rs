//! The seedpipe engine (DESIGN §4, §5): the only API front-ends use.
//!
//! - [`Engine`]: the process-wide slab pool, hash pool and torrent registry.
//! - [`TorrentHandle`]: one torrent; [`TorrentHandle::open`] returns a
//!   [`FileReader`], a stream of verified bytes for an HTTP body.
//!
//! Each torrent runs one actor task that owns its scheduler and store, plus one task
//! per peer connection and one connector task that dials discovered peers.

mod actor;
mod adds;
mod banlist;
#[cfg(feature = "blocklist")]
mod blocklist;
#[cfg(not(feature = "blocklist"))]
#[path = "blocklist_off.rs"]
mod blocklist;
mod burst;
mod choke;
mod clock;
/// Public only with the `fuzzing` feature, for the `container` fuzz target.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod container;
#[cfg(not(feature = "fuzzing"))]
mod container;
pub use container::{MatroskaTrack, ProbedTracks, TrackKind};
#[cfg(feature = "proxy")]
mod egress;
mod ext;
pub mod fetch_guard;
mod hash;
mod health;
mod known_peers;
mod listen;
mod media_info;
mod meta;
pub mod metrics;
mod network;
mod outbox;
mod peer;
mod persist;
mod portmap;
mod prebuffer;
pub mod probe;
mod public_trackers;
mod rate;
mod reader;
mod settings;
mod smartban;
mod store;
mod supervisor;
mod telemetry;
mod temporary;
mod upnp;

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures::StreamExt;
/// A `reqwest` client builder with working HTTPS roots on every target (Android too).
pub use seedpipe_discovery::http_client;
/// Make ring the rustls crypto provider; needed before any `reqwest` client is built.
pub use seedpipe_discovery::install_crypto_provider;
use seedpipe_discovery::{
    DhtNodes, DhtSource, LsdSource, ManualSource, MetadataProgress, Origin, PeerBook, PeerSource,
    SourceCtx, TrackerClients, TrackerSource, Transfer, TransferStats, WarmSource, discover,
    parse_magnet, resolve_metadata_with_progress,
};
use seedpipe_sched::SchedConfig;
use seedpipe_store::{PoolConfig, SlabPool, TorrentShared};
use seedpipe_types::{Clock, FileIdx, ReaderId, Tick};
use seedpipe_wire::{
    Capabilities, DialError, DialStep, Dialer, Handshake, Patience, PeerConnection, Route,
    SocketSupervisor, TcpTransport, Transport, TransportKind, WireError,
};
pub use seedpipe_wire::{Encryption, Id20};
use tokio::{
    sync::{Notify, Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub use actor::TorrentCounters;
pub use adds::AddJob;
pub use burst::BurstStatus;
pub use clock::MonoClock;
pub use container::MediaTrack;
pub use hash::HashPool;
pub use health::StreamHealth;
pub use media_info::MediaInfo;
pub use meta::{FileInfo, Meta, MetaError};
pub use metrics::{
    CounterVec, DialResult, EngineMetrics, Histogram, HistogramSnapshot, HotCounter,
};
pub use persist::{Entry, ResumeItem, Summary};
pub use prebuffer::{DEFAULT_PREBUFFER_SECS, PrebufferStatus};
pub use rate::MIN_RATE as MIN_RATE_LIMIT;
pub use reader::{FileReader, ReadError};
pub use seedpipe_sched::BurstState;
pub use seedpipe_sched::{AutoBuffer, BufferAsk};
pub use settings::{
    CACHE_MIB_RANGE, ENGINE_SETTINGS_KEY, EngineSettings, Locked, PEERS_RANGE, RATE_KIB_RANGE,
    STALL_TIMEOUT_RANGE,
};
pub use store::{
    FINISHED_OFFSET_PERCENT, FINISHED_TIME_PERCENT, MemStore, MetaStore, NoStore, Restored, Resume,
    StoreError, StoredFile, TorrentCategory, TorrentDetails, TorrentRecord, Watched,
};
pub use telemetry::{StreamTelemetry, TorrentTelemetry};

use actor::{ActorMsg, INBOX};
use reader::ReaderState;

/// Engine configuration.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Payload memory cap (DESIGN §6). Raised to 4 pieces of the largest-piece
    /// torrent registered, up to [`PAYLOAD_CEILING_BYTES`] (or this, if larger).
    pub cache_bytes: u64,
    /// Cache burst (DESIGN §6.4): the most the payload cap may grow to, in
    /// total, while a reader is download-bound and more readahead would make it
    /// faster; back to `cache_bytes` within about 10 s after. Not above
    /// `cache_bytes` (0 included): off. Within it, the cap grows no further than
    /// `cache_bytes` plus what the platform allows
    /// ([`Self::burst_allowance`], [`Engine::set_burst_allowance`]). Desktop
    /// 256 MiB, TV 128 MiB.
    pub cache_burst_bytes: u64,
    /// What the platform allows the cache burst above `cache_bytes` at start,
    /// in bytes; [`Engine::set_burst_allowance`] changes it while running.
    /// 0 by default: the burst waits until whoever runs the engine has
    /// measured the host's memory (the desktop daemon and `seedpipe stream`
    /// at once, then every 5 s; the TV app with each status poll), so an
    /// embedder that never does gets no burst.
    pub burst_allowance: u64,
    /// Connected peers per torrent.
    pub peer_target: usize,
    /// Concurrent dials per torrent. Up to twice as many while it has few peers
    /// and the earlier ones do not answer.
    pub dial_concurrency: usize,
    /// Fresh connections dialled (or accepted) past the peer target at once to
    /// replace useless or slow peers (desktop 4, TV 3).
    pub replace_dials: usize,
    pub peer_id: Id20,
    /// Scheduler tuning; `cap_bytes` is overridden by `cache_bytes`.
    pub sched: SchedConfig,
    /// Hash threads; `None` = min(2, cores - 1).
    pub hash_threads: Option<usize>,
    /// Use the mainline DHT to find peers (started on first use).
    pub dht: bool,
    /// DHT routers to bootstrap from (`host:port`); `None`: the public ones.
    pub dht_bootstrap: Option<Vec<String>>,
    /// How long resolving a magnet's metadata may take.
    pub metadata_timeout: Duration,
    /// Where to accept peers (TCP and uTP on one port); `[::]` takes IPv6 and
    /// IPv4 peers. Port 0 picks a free port; with a store, the one picked first
    /// is kept across restarts while it stays free. A port that cannot be bound
    /// falls back to a free one ([`Engine::listen_error`] says why). `None`, or
    /// no port at all: outbound TCP only.
    pub listen: Option<SocketAddr>,
    /// Ask a built-in list of public trackers for peers too, for every torrent
    /// that is not private. Only with `dht` on: a host that keeps its torrents
    /// off the DHT does not want them on public trackers either.
    pub public_trackers: bool,
    /// Map the peer port on the router (UPnP IGD), so peers behind NAT can reach us.
    pub upnp: bool,
    /// Map the peer port with NAT-PMP or PCP: one small UDP exchange with the
    /// default gateway per lease, so cheap enough to be on everywhere.
    pub natpmp: bool,
    /// Local service discovery (BEP 14): find peers of the same torrent on the
    /// LAN by multicast. Never for private torrents.
    pub lsd: bool,
    /// Where peer, tracker and DHT traffic may leave this host; nothing leaves
    /// another way (see `egress.rs`). `None`: anywhere.
    #[cfg(feature = "proxy")]
    pub egress: Option<seedpipe_wire::Egress>,
    /// Let [`Engine::http_client`] reach loopback, LAN and other non-public
    /// addresses, for `.torrent` links of an indexer on this host or its LAN.
    /// Off: a client that hands the server a URL cannot make it reach them
    /// ([`fetch_guard`]).
    pub fetch_private: bool,
    /// Ask GitHub about once a day whether a newer seedpipe release is out, so
    /// the console and the TV app can say so. The engine itself never checks:
    /// the daemon that hosts it does (`seedpipe_httpd::update`).
    pub update_check: bool,
    /// A reader whose player has not asked for bytes for this long is Paused: its
    /// readahead lapses and it no longer counts as active (DESIGN §9).
    pub pause_after: Duration,
    /// How long to keep peers and cached pieces after the last reader closes.
    pub sleep_after: Duration,
    /// While every reader is Paused, how long the torrent stays warm before it
    /// sleeps: its best few peers stay connected and the paused readers' critical
    /// pieces stay in memory (the verified ones survive the sleep too). Zero
    /// turns the warm phase off: a paused torrent sleeps after `sleep_after`
    /// with all its peers until then.
    pub keep_warm: Duration,
    /// With persistence, a loaded torrent asleep this long with no stream open
    /// is unloaded back to its stored record: its actor, scheduler, piece table
    /// and peer book are freed, and its next use loads it again (CDX-6). `None`
    /// keeps every loaded torrent until removed, as without persistence.
    pub idle_unload: Option<Duration>,
    /// A prebuffer session ends this long after its last prebuffer or status call.
    pub prebuffer_lease: Duration,
    /// How long a temporary torrent ([`AddOptions::temporary`]) stays asleep
    /// with no stream or prebuffer before it is removed.
    pub temporary_linger: Duration,
    /// Why the state store could not be opened when persistence was wanted: the
    /// engine then runs without one and reports this (status, `/metrics`).
    pub store_error: Option<String>,
    /// Engine-wide download limit in bytes per second (0: none). Changed while
    /// running with [`Engine::set_rate_limits`].
    pub download_limit: u64,
    /// Engine-wide upload limit in bytes per second (0: none).
    pub upload_limit: u64,
    /// An IP blocklist file (P2P, DAT or CIDR lines), read when a torrent first
    /// needs peers or a peer first connects. No peer connection uses a listed
    /// address. Needs the `blocklist` feature; without it this is ignored.
    pub blocklist: Option<std::path::PathBuf>,
    /// Protocol encryption (MSE/PE) for peer connections: `Prefer` by default in
    /// builds with the `mse` feature, else `Off`. Anything but `Off`
    /// needs the `mse` feature; without it `Prefer` stays plaintext and
    /// `Require` refuses every peer connection.
    pub encryption: Encryption,
    /// Watch this host's routes and addresses. A test whose loopback peers must
    /// stay connected turns it off: a route change on the machine running it
    /// drops every peer.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub watch_network: bool,
}

/// The most the payload cap may be raised to hold 4 pieces of one torrent when
/// `cache_bytes` is smaller: a torrent needing more is refused, so a crafted or
/// huge-piece torrent cannot push a small host's memory to 1 GiB.
pub const PAYLOAD_CEILING_BYTES: u64 = 256 << 20;

/// See [`EngineConfig::services`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Services {
    pub dht: bool,
    pub lsd: bool,
    pub upnp: bool,
    pub natpmp: bool,
}

impl Services {
    /// What is left of these when peer traffic leaves only through an egress
    /// (`egress`), a SOCKS5 proxy when `proxy`: a proxy carries no DHT, and
    /// with any egress nothing talks to the LAN.
    pub fn through(self, egress: bool, proxy: bool) -> Self {
        Self {
            dht: self.dht && !proxy,
            lsd: self.lsd && !egress,
            upnp: self.upnp && !egress,
            natpmp: self.natpmp && !egress,
        }
    }
}

impl EngineConfig {
    /// Fit the listen address to where peer traffic may leave
    /// ([`EngineConfig::egress`]), as every start does: none behind a proxy.
    pub fn fit_egress(&mut self) {
        #[cfg(feature = "proxy")]
        egress::prepare(self);
    }

    /// Which network services an engine with this configuration uses, given
    /// where its traffic may leave: a proxy carries no DHT, and with any
    /// egress set nothing talks to the LAN.
    pub fn services(&self) -> Services {
        let wanted = Services {
            dht: self.dht,
            lsd: self.lsd,
            upnp: self.upnp,
            natpmp: self.natpmp,
        };
        #[cfg(feature = "proxy")]
        let wanted = wanted.through(
            self.egress.is_some(),
            matches!(self.egress, Some(seedpipe_wire::Egress::Socks5(_))),
        );
        wanted
    }

    /// The largest payload cap a torrent may require (4 pieces).
    pub fn payload_ceiling(&self) -> u64 {
        self.cache_bytes.max(PAYLOAD_CEILING_BYTES)
    }

    /// Bounded memory and concurrency for Android TV and other small hosts.
    /// Port mapping is as on the desktop: in a small swarm the peers that can
    /// only dial us decide the speed, and many home routers speak UPnP alone.
    pub fn tv() -> Self {
        Self {
            cache_bytes: 32 << 20,
            peer_target: 40,
            dial_concurrency: 16,
            replace_dials: 3,
            sched: SchedConfig::tv(),
            hash_threads: Some(1),
            cache_burst_bytes: 128 << 20,
            ..Self::default()
        }
    }
}

/// The Azureus-style start of our peer ID (BEP 20): `-`, a two-letter client
/// code, four version digits, `-`. The code is "SE", which no client in the
/// libtorrent (identify_client.cpp), Transmission (clients.cc), WebTorrent
/// (bittorrent-peerid) or wiki.theory.org lists uses in any case, as of 2026-12.
/// ("SP", used before, is BitSpirit's, which some private trackers ban.)
/// The digits are major, minor, patch and 0, each in base 36 as those
/// parsers read them, so 0.1.0 is `-SE0100-`; a part above 35 shows as Z.
const PEER_ID_PREFIX: [u8; 8] = {
    const fn digit(part: &str) -> u8 {
        let bytes = part.as_bytes();
        let mut value = 0u32;
        let mut i = 0;
        while i < bytes.len() {
            value = value * 10 + (bytes[i] - b'0') as u32;
            i += 1;
        }
        match value {
            0..=9 => b'0' + value as u8,
            10..=35 => b'A' + (value - 10) as u8,
            _ => b'Z',
        }
    }
    [
        b'-',
        b'S',
        b'E',
        digit(env!("CARGO_PKG_VERSION_MAJOR")),
        digit(env!("CARGO_PKG_VERSION_MINOR")),
        digit(env!("CARGO_PKG_VERSION_PATCH")),
        b'0',
        b'-',
    ]
};

impl Default for EngineConfig {
    fn default() -> Self {
        let mut id = [0u8; 20];
        id[..8].copy_from_slice(&PEER_ID_PREFIX);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64)
            ^ (std::process::id() as u64).rotate_left(32);
        let mut x = seed | 1;
        for b in &mut id[8..] {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = b'0' + (x % 10) as u8;
        }
        Self {
            cache_bytes: 64 << 20,
            cache_burst_bytes: 256 << 20,
            burst_allowance: 0,
            peer_target: 80,
            dial_concurrency: 32,
            replace_dials: 4,
            peer_id: Id20::new(id),
            sched: SchedConfig::default(),
            hash_threads: None,
            dht: true,
            public_trackers: true,
            dht_bootstrap: None,
            metadata_timeout: Duration::from_secs(60),
            listen: Some(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0))),
            pause_after: Duration::from_secs(30),
            sleep_after: Duration::from_secs(3),
            keep_warm: Duration::from_secs(300),
            idle_unload: Some(Duration::from_secs(30 * 60)),
            prebuffer_lease: Duration::from_secs(60),
            temporary_linger: Duration::from_secs(5 * 60),
            upnp: true,
            natpmp: true,
            lsd: true,
            #[cfg(feature = "proxy")]
            egress: None,
            fetch_private: false,
            update_check: true,
            store_error: None,
            download_limit: 0,
            upload_limit: 0,
            blocklist: None,
            encryption: if Encryption::SUPPORTED {
                Encryption::Prefer
            } else {
                Encryption::Off
            },
            #[cfg(any(test, feature = "test-hooks"))]
            watch_network: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Meta(#[from] MetaError),
    #[error("torrent already added")]
    Exists,
    #[error("no such torrent")]
    NotFound,
    #[error("no such file")]
    NoSuchFile,
    #[error("range not satisfiable")]
    BadRange,
    #[error("the torrent is busy; retry")]
    Busy,
    #[error("the engine is shutting down")]
    ShuttingDown,
    #[error("not a magnet link, info hash or torrent file: {0}")]
    BadLink(String),
    #[error("could not read the torrent file: {0}")]
    Io(#[from] std::io::Error),
    #[error("metadata: {0}")]
    Metadata(String),
    /// Four pieces would not fit the payload ceiling ([`EngineConfig::payload_ceiling`]).
    #[error("piece length {piece_len} needs {} bytes of memory; the limit is {limit}", piece_len * 4)]
    PieceTooLarge { piece_len: u64, limit: u64 },
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A bug: a task panicked. Retrying will not help.
    #[error("internal error: {0}")]
    Internal(&'static str),
    /// [`Engine::cancel_add`] stopped this magnet add.
    #[error("the add was cancelled")]
    Cancelled,
    /// The torrent is temporary ([`AddOptions::temporary`]): nothing about it is kept.
    #[error("the torrent is temporary, so nothing about it is kept")]
    Temporary,
}

/// How to reach peers for a torrent.
#[derive(Clone, Default)]
pub struct AddOptions {
    /// Peers to dial directly (tests, LAN seeders).
    pub peers: Vec<SocketAddr>,
    /// Extra discovery sources (DHT, trackers).
    pub sources: Vec<Arc<dyn PeerSource>>,
    /// Play without keeping: the torrent is never written to the store and is
    /// removed once idle for [`EngineConfig::temporary_linger`]. An add without
    /// this flag keeps a temporary torrent from then on; an add with it leaves
    /// a kept torrent kept.
    pub temporary: bool,
}

/// Drops a magnet's `adding` entry when its task ends, however it ends. A
/// cancelled task is dropped some time after its entry was removed, when a
/// newer add of the same hash may hold the slot: only its own entry goes.
struct AddingEntry {
    engine: Engine,
    info_hash: Id20,
    job: Arc<adds::AddProgress>,
}

impl Drop for AddingEntry {
    fn drop(&mut self) {
        let mut adding = lock(&self.engine.inner.adding);
        if adding
            .get(&self.info_hash)
            .is_some_and(|entry| entry.is(&self.job))
        {
            adding.remove(&self.info_hash);
        }
    }
}

struct EngineInner {
    cfg: EngineConfig,
    pool: SlabPool,
    /// The cache burst (lock after `torrents`, never before).
    burst: std::sync::Mutex<burst::Controller>,
    hash: HashPool,
    clock: Arc<MonoClock>,
    dialer: Arc<Dialer>,
    /// Port peers can reach us on (0 when not listening).
    port: u16,
    /// Why binding `cfg.listen`'s port failed, when it did (the engine then
    /// listens on another port, or not at all).
    listen_error: Option<String>,
    torrents: Arc<RwLock<HashMap<Id20, TorrentHandle>>>,
    cancel: CancellationToken,
    sweeper: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// The shared DHT once started; `dht_init` serializes starting it. Shutdown
    /// takes it out, which stops it.
    dht: std::sync::Mutex<Option<Arc<DhtSource>>>,
    dht_init: tokio::sync::Mutex<bool>,
    /// A hash of the DHT nodes last written to the store (0: none yet), so an
    /// unchanged table is not rewritten and fsynced every save period.
    dht_saved: AtomicU64,
    /// The tracker clients every torrent announces through, made on first use.
    /// Shutdown takes them, which stops the UDP socket once the sources are gone.
    trackers: tokio::sync::Mutex<Option<TrackerClients>>,
    /// The client of [`Engine::http_client`], made on first use.
    http: std::sync::OnceLock<std::io::Result<reqwest::Client>>,
    network_changes: watch::Sender<()>,
    /// Bumped when the local addresses change: every torrent announces afresh.
    reannounce: watch::Sender<()>,
    /// Local service discovery once started, as the DHT (`lsd_init`).
    lsd: std::sync::Mutex<Option<Arc<LsdSource>>>,
    lsd_init: tokio::sync::Mutex<bool>,
    /// Port mapping (UPnP, NAT-PMP/PCP) has started; it starts with the first
    /// torrent that looks for peers beyond its configured ones.
    mapping: std::sync::atomic::AtomicBool,
    /// The port-mapping tasks, awaited on shutdown so they can delete their
    /// mappings (each gives that at most two seconds).
    mappers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Engine-wide totals for `/metrics`, shared with every torrent's counters.
    metrics: Arc<EngineMetrics>,
    /// Persistence (DESIGN §11.1); `NoStore` unless started with a store.
    store: Arc<dyn MetaStore>,
    persistent: bool,
    /// Records of every persisted torrent, loaded or not (lock after `torrents`).
    records: std::sync::Mutex<HashMap<Id20, persist::RecState>>,
    /// Serializes persistent registration, deletion, loading and write retries.
    wake: Arc<tokio::sync::Mutex<()>>,
    /// Magnet adds in flight by info hash. Each runs in its own task, so a caller
    /// that gives up (an HTTP timeout) does not cancel it and a retry joins it.
    adding: std::sync::Mutex<HashMap<Id20, adds::InFlight>>,
    /// Magnet adds that failed recently, for [`Engine::add_jobs`].
    failed_adds: std::sync::Mutex<adds::Failed>,
    /// Upload payload queued to peers, engine-wide (capped).
    uploads: Arc<outbox::UploadBudget>,
    /// Engine-wide transfer rate limits, shared by every peer.
    limits: Arc<rate::RateLimits>,
    blocklist: Option<Arc<blocklist::PeerBlocklist>>,
}

/// [`http_client`] whose connections leave only as [`EngineConfig::egress`]
/// says, as HTTP tracker announces do, or not at all: for requests made
/// outside an engine with its settings, such as the `.torrent` link of a
/// one-shot command. An error when this build or system cannot send HTTP that
/// way; nothing may then be sent.
pub fn http_client_for(cfg: &EngineConfig) -> std::io::Result<reqwest::ClientBuilder> {
    #[cfg(feature = "proxy")]
    if let Some(egress) = &cfg.egress {
        return seedpipe_discovery::http_client_via(egress);
    }
    let _ = cfg; // nothing to honour without the `proxy` feature
    Ok(http_client())
}

/// The client of [`Engine::http_client`] for `cfg`. Unless
/// `cfg.fetch_private`, it connects only to public addresses
/// ([`fetch_guard`]). Through a SOCKS5 proxy, which resolves names itself,
/// only the hosts written in URLs can be checked (by the caller). The system's
/// proxy settings are ignored: such a proxy would resolve names past the check.
fn user_http_client(cfg: &EngineConfig) -> std::io::Result<reqwest::Client> {
    let builder = http_client_for(cfg)?.redirect(reqwest::redirect::Policy::none());
    // `proxy()` already turned the system's proxy off.
    #[cfg(feature = "proxy")]
    let socks = matches!(cfg.egress, Some(seedpipe_wire::Egress::Socks5(_)));
    #[cfg(not(feature = "proxy"))]
    let socks = false;
    let builder = match (socks, cfg.fetch_private) {
        (true, _) => builder,
        (false, true) => builder.no_proxy(),
        (false, false) => builder.no_proxy().dns_resolver(fetch_guard::PublicOnly),
    };
    builder.build().map_err(std::io::Error::other)
}

/// A detached magnet add every caller for that info hash awaits.
type Adding = futures::future::Shared<
    futures::future::BoxFuture<'static, Result<(TorrentHandle, bool), Arc<EngineError>>>,
>;

impl EngineError {
    /// A magnet's metadata did not arrive within `metadata_timeout`: a later
    /// try may find peers. Other metadata errors are not timeouts.
    pub fn is_metadata_timeout(&self) -> bool {
        matches!(self, Self::Metadata(why)
            if why == METADATA_TIMED_OUT || *why == seedpipe_wire::MetadataError::Timeout.to_string())
    }

    /// A copy of a shared add's error for each caller (sources that cannot be
    /// cloned keep their message and HTTP meaning).
    fn duplicate(&self) -> Self {
        match self {
            Self::Exists => Self::Exists,
            Self::NotFound => Self::NotFound,
            Self::NoSuchFile => Self::NoSuchFile,
            Self::BadRange => Self::BadRange,
            Self::Busy | Self::Store(_) => Self::Busy,
            Self::ShuttingDown => Self::ShuttingDown,
            Self::Metadata(s) => Self::Metadata(s.clone()),
            Self::BadLink(s) => Self::BadLink(s.clone()),
            // Invalid metadata from the swarm: retrying will not help.
            Self::Meta(e) => Self::BadLink(e.to_string()),
            Self::Io(e) => Self::BadLink(e.to_string()),
            &Self::PieceTooLarge { piece_len, limit } => Self::PieceTooLarge { piece_len, limit },
            &Self::Internal(why) => Self::Internal(why),
            Self::Cancelled => Self::Cancelled,
            Self::Temporary => Self::Temporary,
        }
    }
}

/// Where a torrent comes from.
#[derive(Clone, Debug)]
pub enum Link {
    Magnet {
        info_hash: Id20,
        trackers: Vec<String>,
    },
    /// The bytes of a `.torrent` file.
    Torrent(Vec<u8>),
}

impl Link {
    /// A magnet URI, a 40-character hex info hash, or a path to a `.torrent` file.
    pub fn parse(input: &str) -> Result<Self, EngineError> {
        if input.starts_with("magnet:") {
            let m = parse_magnet(input).map_err(EngineError::BadLink)?;
            let info_hash = m
                .as_id20()
                .ok_or_else(|| EngineError::BadLink("a v1 info hash is required".into()))?;
            return Ok(Self::Magnet {
                info_hash,
                trackers: m.trackers,
            });
        }
        if input.len() == 40 && input.bytes().all(|b| b.is_ascii_hexdigit()) {
            let info_hash: Id20 = input
                .parse()
                .map_err(|_| EngineError::BadLink(input.to_string()))?;
            return Ok(Self::Magnet {
                info_hash,
                trackers: Vec::new(),
            });
        }
        Ok(Self::Torrent(std::fs::read(input)?))
    }
}

/// The engine. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

impl Engine {
    /// Start the engine on the current tokio runtime. Binds the peer listener when
    /// `cfg.listen` is set (falling back to outbound-only if that fails).
    pub async fn start(cfg: EngineConfig) -> Self {
        Self::start_inner(cfg, Arc::new(NoStore), false).await
    }

    /// Start with a persistent store: added torrents are saved and come back with
    /// [`Engine::restore`]. Store calls run on blocking threads.
    pub async fn start_with_store(cfg: EngineConfig, store: Arc<dyn MetaStore>) -> Self {
        Self::start_inner(cfg, store, true).await
    }

    async fn start_inner(
        mut cfg: EngineConfig,
        store: Arc<dyn MetaStore>,
        persistent: bool,
    ) -> Self {
        cfg.dial_concurrency = cfg.dial_concurrency.min(cfg.peer_target);
        let clock = Arc::new(MonoClock::new());
        let pool = SlabPool::new(
            PoolConfig {
                cap_bytes: cfg.cache_bytes,
                ..PoolConfig::default()
            },
            clock.clone(),
        );
        let hash = match cfg.hash_threads {
            Some(n) => HashPool::with_threads(n),
            None => HashPool::new(),
        };
        let tcp: Arc<dyn Transport> = Arc::new(TcpTransport);
        cfg.fit_egress();
        #[cfg(feature = "proxy")]
        let tcp = cfg.egress.as_ref().map_or(tcp, egress::tcp);
        let cancel = CancellationToken::new();
        let torrents: Arc<RwLock<HashMap<Id20, TorrentHandle>>> = Arc::default();
        let metrics = Arc::<EngineMetrics>::default();
        let blocklist = cfg
            .blocklist
            .clone()
            .and_then(|path| blocklist::PeerBlocklist::open(path, metrics.clone()))
            .map(Arc::new);
        let vetted = |inner: Arc<dyn Transport>, count: bool| match &blocklist {
            Some(list) => list.vet(inner, count),
            None => inner,
        };
        let tcp = vetted(tcp, true);
        let device: std::io::Result<Option<seedpipe_wire::BindDevice>> = Ok(None);
        #[cfg(feature = "proxy")]
        let device = cfg.egress.as_ref().map_or(device, egress::listen_device);
        let (supervisor, listen_error) = match (cfg.listen, device) {
            (Some(addr), Ok(device)) => listen::bind(addr, device, &store, persistent).await,
            (Some(addr), Err(error)) => {
                tracing::warn!(%addr, %error, "cannot listen for peers; outbound only");
                (None, Some(error.to_string()))
            }
            (None, _) => (None, None),
        };
        // Allow four torrents to dial at twice their configured concurrency (what
        // one with few peers may reach), with room for both transports in each
        // race. The connectors still enforce their individual peer and dial limits.
        let attempts = cfg.dial_concurrency.saturating_mul(16).max(32);
        if cfg.encryption == Encryption::Require && !Encryption::SUPPORTED {
            tracing::error!(
                "encryption is required but this build has no protocol encryption (the mse feature); refusing every peer connection"
            );
        } else if cfg.encryption != Encryption::Off && !Encryption::SUPPORTED {
            tracing::warn!(
                "this build has no protocol encryption (the mse feature); connecting in plaintext"
            );
        }
        let (dialer, port) = match &supervisor {
            Some(s) => (
                Dialer::with_limit(tcp, Some(vetted(s.utp(), false)), attempts),
                s.local_addr().port(),
            ),
            None => (Dialer::with_limit(tcp, None, attempts), 0),
        };
        let dialer = Arc::new(dialer.with_encryption(cfg.encryption));
        if let Some(s) = supervisor {
            tokio::spawn(accept_loop(
                s,
                torrents.clone(),
                cfg.peer_id,
                metrics.clone(),
                blocklist.clone(),
                dialer.clone(),
                cancel.clone(),
            ));
        }
        let (network_changes, _) = watch::channel(());
        let (reannounce, _) = watch::channel(());
        let cache_bytes = cfg.cache_bytes;
        let (download_limit, upload_limit) = (cfg.download_limit, cfg.upload_limit);
        let burst = burst::Controller::new(cache_bytes, cfg.cache_burst_bytes, cfg.burst_allowance);
        let bursts = burst.configured();
        #[cfg(any(test, feature = "test-hooks"))]
        let watch_network = cfg.watch_network;
        #[cfg(not(any(test, feature = "test-hooks")))]
        let watch_network = true;
        let inner = Arc::new(EngineInner {
            dialer,
            port,
            listen_error,
            cfg,
            pool: pool.clone(),
            burst: std::sync::Mutex::new(burst),
            hash,
            clock,
            torrents,
            cancel: cancel.clone(),
            sweeper: std::sync::Mutex::new(None),
            dht: std::sync::Mutex::new(None),
            dht_init: tokio::sync::Mutex::new(false),
            dht_saved: AtomicU64::new(0),
            trackers: tokio::sync::Mutex::new(None),
            http: std::sync::OnceLock::new(),
            network_changes,
            reannounce,
            lsd: std::sync::Mutex::new(None),
            lsd_init: tokio::sync::Mutex::new(false),
            mapping: std::sync::atomic::AtomicBool::new(false),
            mappers: std::sync::Mutex::new(Vec::new()),
            metrics,
            store,
            persistent,
            records: std::sync::Mutex::default(),
            wake: Arc::new(tokio::sync::Mutex::new(())),
            adding: std::sync::Mutex::default(),
            failed_adds: std::sync::Mutex::default(),
            uploads: outbox::UploadBudget::new(cache_bytes),
            limits: Arc::new(rate::RateLimits::new(download_limit, upload_limit)),
            blocklist,
        });
        if persistent {
            tokio::spawn(persist::run(Arc::downgrade(&inner), cancel.clone()));
        }
        if watch_network {
            tokio::spawn(network::monitor(Arc::downgrade(&inner), cancel.clone()));
        }
        if bursts {
            tokio::spawn(burst::run(Arc::downgrade(&inner), cancel.clone()));
        }
        tokio::spawn(temporary::run(Arc::downgrade(&inner), cancel.clone()));
        let sweeper = tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    _ = every.tick() => pool.sweep(),
                }
            }
        });
        *inner
            .sweeper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sweeper);
        Self { inner }
    }

    pub fn pool(&self) -> &SlabPool {
        &self.inner.pool
    }

    pub fn config(&self) -> &EngineConfig {
        &self.inner.cfg
    }

    pub fn uptime(&self) -> Duration {
        Duration::from_micros(self.inner.clock.now())
    }

    pub fn stall_warnings(&self) -> u64 {
        self.inner.metrics.stall_warnings.load(Ordering::Relaxed)
    }

    /// Change what the platform allows the cache burst above the configured cap
    /// (bytes; 0 turns it off for now). A lower allowance shrinks the cap at
    /// once: memory no reader protects is freed and the cap follows it down,
    /// the rest on the controller's next ticks. No effect without a configured
    /// burst ([`EngineConfig::cache_burst_bytes`]).
    pub fn set_burst_allowance(&self, bytes: u64) {
        let torrents = self.list();
        let applied = {
            let mut ctl = lock(&self.inner.burst);
            ctl.set_allowance(bytes);
            ctl.step(
                self.inner.clock.now(),
                burst::demand(&torrents, self.inner.clock.now()),
                &self.inner.pool,
            )
        };
        if applied == burst::Applied::Changed {
            burst::wake(&torrents);
        }
    }

    /// Where the cache burst stands.
    pub fn burst_status(&self) -> BurstStatus {
        lock(&self.inner.burst).status(&self.inner.pool)
    }

    /// Upload payload queued to peers now (capped engine-wide).
    pub fn upload_queued_bytes(&self) -> u64 {
        self.inner.uploads.pinned()
    }

    /// The engine-wide (download, upload) limits in bytes per second; 0 is none.
    pub fn rate_limits(&self) -> (u64, u64) {
        let limits = &self.inner.limits;
        (limits.download.get(), limits.upload.get())
    }

    /// Merged address ranges in the IP blocklist; `None` without one or before
    /// it is first needed (and when it could not be read).
    pub fn blocklist_ranges(&self) -> Option<usize> {
        self.inner.blocklist.as_ref()?.ranges()
    }

    /// Change the engine-wide limits at once (bytes per second; 0 is none, and
    /// others are raised to [`MIN_RATE_LIMIT`]).
    pub fn set_rate_limits(&self, download: u64, upload: u64) {
        let limits = &self.inner.limits;
        limits.download.set(download);
        limits.upload.set(upload);
    }

    /// Engine-wide totals, monotonic for the life of the engine.
    pub fn metrics(&self) -> &EngineMetrics {
        &self.inner.metrics
    }

    /// Hash threads in use.
    pub fn hash_threads(&self) -> usize {
        self.inner.hash.threads()
    }

    /// Nodes in the DHT routing tables (IPv4 and IPv6), or `None` while the DHT
    /// is not running. Two short read locks; never waits on the network.
    pub fn dht_nodes(&self) -> Option<usize> {
        let dht = lock(&self.inner.dht).clone()?;
        Some(dht.routing_nodes())
    }

    /// Report that the local network path changed.
    pub fn notify_network_changed(&self) {
        self.rebootstrap_dht();
        self.reannounce();
        self.notify_peers_network_changed();
    }

    /// Make every torrent announce afresh (trackers and the DHT) and restart its
    /// discovery, keeping its connected peers: the swarm learns our new address
    /// now rather than at the trackers' next interval.
    fn reannounce(&self) {
        self.inner.reannounce.send_replace(());
    }

    fn rebootstrap_dht(&self) {
        if let Some(dht) = lock(&self.inner.dht).as_ref() {
            dht.rebootstrap();
        }
    }

    fn notify_peers_network_changed(&self) {
        self.inner.network_changes.send_replace(());
    }

    /// The port peers can reach us on (0 when not listening).
    pub fn peer_port(&self) -> u16 {
        self.inner.port
    }

    /// Where peer traffic may leave this host, for status; `None` when anywhere
    /// (always without the `proxy` feature). Never shows proxy credentials.
    pub fn egress(&self) -> Option<String> {
        #[cfg(feature = "proxy")]
        return self.inner.cfg.egress.as_ref().map(ToString::to_string);
        #[cfg(not(feature = "proxy"))]
        None
    }

    /// The HTTP client for requests made for the engine's users, such as a
    /// `.torrent` link a client hands the server. It connects only as
    /// [`EngineConfig::egress`] says, as HTTP tracker announces do, or fails.
    /// It follows no redirects: the caller decides where each may lead. Made
    /// on first use and kept for the engine's life. An error when this build
    /// or system cannot send HTTP that way; nothing is then sent at all.
    pub fn http_client(&self) -> Result<&reqwest::Client, &std::io::Error> {
        self.inner
            .http
            .get_or_init(|| user_http_client(&self.inner.cfg))
            .as_ref()
    }

    /// Why the configured peer port could not be bound at start (in use, or a
    /// privileged port). The engine then listens on a free port instead
    /// ([`peer_port`](Self::peer_port)), or runs outbound-only when no port
    /// could be bound (`peer_port` is 0).
    pub fn listen_error(&self) -> Option<&str> {
        self.inner.listen_error.as_deref()
    }

    fn registry(&self) -> std::sync::RwLockReadGuard<'_, HashMap<Id20, TorrentHandle>> {
        self.inner
            .torrents
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn registry_mut(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<Id20, TorrentHandle>> {
        self.inner
            .torrents
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get(&self, info_hash: &Id20) -> Option<TorrentHandle> {
        self.registry().get(info_hash).cloned()
    }

    pub fn list(&self) -> Vec<TorrentHandle> {
        self.registry().values().cloned().collect()
    }

    /// The shared DHT, started on first use (None if disabled or it failed to bind).
    async fn dht(&self) -> Option<Arc<DhtSource>> {
        if !self.inner.cfg.dht {
            return None;
        }
        let current = || {
            self.inner
                .dht
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        if let Some(d) = current() {
            return Some(d);
        }
        let mut tried = self.inner.dht_init.lock().await;
        if *tried || self.inner.cancel.is_cancelled() {
            return current();
        }
        *tried = true;
        let saved = self.load_dht_nodes().await.unwrap_or_else(|| DhtNodes {
            id: self.inner.cfg.peer_id,
            nodes: Vec::new(),
        });
        let any = [
            SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
            SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
        ];
        let (addrs, device) = (any.to_vec(), None);
        #[cfg(feature = "proxy")]
        let (addrs, device) = match &self.inner.cfg.egress {
            Some(egress) => egress::dht(egress)?,
            None => (addrs, device),
        };
        for addr in addrs {
            let bootstrap = self.inner.cfg.dht_bootstrap.clone();
            match DhtSource::bind_on(addr, saved.clone(), bootstrap, device.clone()).await {
                Ok(d) => {
                    let d = Arc::new(d);
                    *self
                        .inner
                        .dht
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(d.clone());
                    return Some(d);
                }
                Err(e) => tracing::warn!(%addr, error = %e, "DHT bind failed"),
            }
        }
        None
    }

    /// The DHT node id and nodes the last run saved (CORE-25), when persistent.
    async fn load_dht_nodes(&self) -> Option<DhtNodes> {
        if !self.inner.persistent {
            return None;
        }
        let store = self.inner.store.clone();
        let read = tokio::task::spawn_blocking(move || store.get_value(DHT_NODES_KEY)).await;
        match read {
            Ok(Ok(Some(bytes))) => {
                let saved = DhtNodes::decode(&bytes);
                tracing::debug!(
                    nodes = saved.as_ref().map(|s| s.nodes.len()),
                    "saved DHT nodes"
                );
                saved
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, "could not read saved DHT nodes");
                None
            }
            _ => None,
        }
    }

    /// Save the running DHT's node id and routing table nodes, when persistent.
    /// An empty table (offline) does not replace a saved one.
    pub(crate) async fn save_dht_nodes(&self) {
        if !self.inner.persistent {
            return;
        }
        let Some(nodes) = lock(&self.inner.dht).as_ref().and_then(|d| d.nodes()) else {
            return;
        };
        if nodes.nodes.is_empty() {
            return;
        }
        let bytes = nodes.encode();
        let hash = {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one(&bytes) | 1
        };
        if self.inner.dht_saved.load(Ordering::Acquire) == hash {
            return;
        }
        let store = self.inner.store.clone();
        let write = tokio::task::spawn_blocking(move || store.put_value(DHT_NODES_KEY, &bytes));
        match write.await {
            Ok(Ok(())) => self.inner.dht_saved.store(hash, Ordering::Release),
            Ok(Err(error)) => tracing::debug!(%error, "could not save DHT nodes"),
            Err(_) => {}
        }
    }

    /// Local service discovery, started on first use; `None` if disabled, when
    /// peers cannot reach us on the LAN (not listening, or on loopback), or
    /// when its socket failed.
    async fn lsd(&self) -> Option<Arc<LsdSource>> {
        if !self.inner.cfg.lsd || !self.reachable() {
            return None;
        }
        if let Some(lsd) = lock(&self.inner.lsd).clone() {
            return Some(lsd);
        }
        let mut tried = self.inner.lsd_init.lock().await;
        if *tried || self.inner.cancel.is_cancelled() {
            return lock(&self.inner.lsd).clone();
        }
        *tried = true;
        let cookie = format!("seedpipe-{}", &self.inner.cfg.peer_id.as_string()[16..]);
        match LsdSource::bind(cookie).await {
            Ok(lsd) => {
                let lsd = Arc::new(lsd);
                *lock(&self.inner.lsd) = Some(lsd.clone());
                Some(lsd)
            }
            Err(error) => {
                tracing::warn!(%error, "local service discovery not started");
                None
            }
        }
    }

    /// Whether other hosts can connect to the peer listener: it is bound, and
    /// not to loopback. Never with an egress set: LSD and port mapping talk to
    /// the LAN outside it.
    fn reachable(&self) -> bool {
        #[cfg(feature = "proxy")]
        if self.inner.cfg.egress.is_some() {
            return false;
        }
        self.inner.port != 0
            && self
                .inner
                .cfg
                .listen
                .is_some_and(|addr| !addr.ip().is_loopback())
    }

    /// Start mapping the peer port on the router (UPnP, NAT-PMP/PCP), once:
    /// with the first torrent that looks for peers in the swarm, so an idle
    /// engine sends nothing.
    fn start_port_mapping(&self) {
        let cfg = &self.inner.cfg;
        if !(cfg.upnp || cfg.natpmp)
            || !self.reachable()
            || self.inner.mapping.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let port = self.inner.port;
        let mut mappers = lock(&self.inner.mappers);
        if cfg.upnp {
            mappers.push(tokio::spawn(upnp::run(
                port,
                self.inner.network_changes.subscribe(),
                self.inner.cancel.clone(),
            )));
        }
        if cfg.natpmp {
            // RFC 6887 §11.1: a random mapping nonce, so no other host can
            // renew or delete the mapping. Not the peer ID: every peer and
            // tracker sees that.
            let nonce: [u8; 12] = rand::random();
            mappers.push(tokio::spawn(portmap::run(
                port,
                nonce,
                self.inner.network_changes.subscribe(),
                self.inner.cancel.clone(),
            )));
        }
    }

    /// Discovery sources for `info_hash`: the caller's, manual peers, trackers and,
    /// unless the torrent is private (BEP 27), public trackers, the DHT and LSD. Any of the last
    /// three starts port mapping.
    async fn sources(
        &self,
        trackers: &[String],
        opts: &AddOptions,
        private: bool,
    ) -> Vec<Arc<dyn PeerSource>> {
        self.sources_and_public(trackers, opts, private).await.0
    }

    /// [`sources`](Self::sources), and which of them is the public trackers.
    async fn sources_and_public(
        &self,
        trackers: &[String],
        opts: &AddOptions,
        private: bool,
    ) -> (Vec<Arc<dyn PeerSource>>, Option<Arc<dyn PeerSource>>) {
        let mut sources = opts.sources.clone();
        if !opts.peers.is_empty() {
            sources.push(Arc::new(ManualSource::new(opts.peers.clone())));
        }
        let urls: Vec<url::Url> = trackers.iter().filter_map(|t| t.parse().ok()).collect();
        let extra = if !private && self.inner.cfg.dht && self.inner.cfg.public_trackers {
            public_trackers::besides(&urls)
        } else {
            Vec::new()
        };
        let mut public = None;
        let mut swarm = !urls.is_empty() || !extra.is_empty();
        if swarm {
            match self.tracker_clients().await {
                Some(clients) => {
                    if !urls.is_empty() {
                        sources.push(Arc::new(TrackerSource::with_clients(urls, clients.clone())));
                    }
                    // Apart from the torrent's own, so that stopping it waits
                    // for those alone.
                    if !extra.is_empty() {
                        let source: Arc<dyn PeerSource> =
                            Arc::new(TrackerSource::with_clients(extra, clients).in_background());
                        sources.push(source.clone());
                        public = Some(source);
                    }
                }
                None => tracing::warn!("no tracker client; trackers skipped"),
            }
        }
        if private {
            tracing::debug!("private torrent: its own trackers only, no DHT or LSD");
        } else {
            if let Some(d) = self.dht().await {
                sources.push(d);
                swarm = true;
            }
            if let Some(l) = self.lsd().await {
                sources.push(l);
                swarm = true;
            }
        }
        if swarm {
            self.start_port_mapping();
        }
        (sources, public)
    }

    /// The shared tracker clients, made on first use (`None` if that failed or
    /// the engine stopped; a later call tries again). A failed rebuild keeps
    /// the clients already made.
    async fn tracker_clients(&self) -> Option<TrackerClients> {
        let mut slot = self.inner.trackers.lock().await;
        #[cfg(feature = "proxy")]
        let via = self.inner.cfg.egress.as_ref().map(egress::trackers);
        if let Some(clients) = slot.as_ref() {
            // With an egress the interface is looked up again: one that was
            // missing when the clients were made carries UDP trackers once it
            // is back (the sources made before keep the old clients).
            #[cfg(feature = "proxy")]
            let stale =
                !clients.udp_trackers() && via.as_ref().is_some_and(|v| v.udp_device.is_some());
            #[cfg(not(feature = "proxy"))]
            let stale = false;
            if !stale {
                return Some(clients.clone());
            }
        }
        if self.inner.cancel.is_cancelled() {
            return None;
        }
        #[cfg(feature = "proxy")]
        let made = match &via {
            Some(via) => TrackerClients::new_via(via).await,
            None => TrackerClients::new().await,
        };
        #[cfg(not(feature = "proxy"))]
        let made = TrackerClients::new().await;
        settle_tracker_clients(&mut slot, made)
    }

    /// Metadata for `link`, fetched from peers for a magnet. Does not add anything.
    pub async fn resolve_meta(&self, link: &Link, opts: &AddOptions) -> Result<Meta, EngineError> {
        self.resolve_meta_counted(link, opts, None)
            .await
            .map(|(meta, _)| meta)
    }

    async fn resolve_meta_counted(
        &self,
        link: &Link,
        opts: &AddOptions,
        progress: Option<&Arc<adds::AddProgress>>,
    ) -> Result<(Meta, WarmSource), EngineError> {
        if self.inner.cancel.is_cancelled() {
            return Err(EngineError::ShuttingDown);
        }
        match link {
            Link::Torrent(bytes) => Ok((Meta::from_torrent(bytes)?, WarmSource::default())),
            Link::Magnet {
                info_hash,
                trackers,
            } => {
                if let Some(t) = self.get(info_hash) {
                    return Meta::from_info(
                        *info_hash,
                        &t.meta().info_bytes,
                        t.meta().trackers.clone(),
                    )
                    .map(|meta| (meta, WarmSource::default()))
                    .map_err(EngineError::from);
                }
                // Privacy is unknown until the info dict arrives.
                let (mut sources, public) = self.sources_and_public(trackers, opts, false).await;
                if let Some(progress) = progress {
                    sources = adds::Counted::wrap(sources, progress);
                }
                let ctx = SourceCtx {
                    peer_id: self.inner.cfg.peer_id,
                    port: self.inner.port,
                    stats: None,
                };
                let unreported = MetadataProgress::default();
                let lookup = progress.map_or(&unreported, |p| &p.metadata);
                let info = resolve_metadata_with_progress(
                    *info_hash,
                    ctx,
                    &sources,
                    &self.inner.dialer,
                    self.inner.cfg.metadata_timeout,
                    lookup,
                )
                .await
                .map_err(|e| EngineError::Metadata(e.to_string()))?;
                // The peers it found, for the torrent to go on with.
                let warm = lookup.take_warm();
                let meta = Meta::from_info(*info_hash, &info, trackers.clone())?;
                // Now known to be private: take it off the public trackers.
                if let Some(public) = public.filter(|_| meta.private) {
                    public.stop().await;
                }
                Ok((meta, warm))
            }
        }
    }

    /// Resolve `link` and add the torrent, finding peers through the same sources
    /// (manual peers, the link's trackers, the DHT). Returns the existing handle if
    /// the torrent is already added.
    pub async fn add_link(
        &self,
        link: &Link,
        opts: AddOptions,
    ) -> Result<TorrentHandle, EngineError> {
        self.add_link_with_outcome(link, opts)
            .await
            .map(|(torrent, _)| torrent)
    }

    /// Return the torrent and whether this call registered it.
    pub async fn add_link_with_outcome(
        &self,
        link: &Link,
        opts: AddOptions,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        self.add_link_with_details(link, opts, TorrentDetails::default())
            .await
    }

    /// Register a torrent with display information. Existing registrations are
    /// unchanged, except that an add without [`AddOptions::temporary`] keeps a
    /// temporary torrent.
    ///
    /// A magnet resolves in a detached task (bounded by `metadata_timeout`):
    /// dropping this future does not cancel it, and concurrent or retried calls for
    /// the same info hash join it (all of them see its `created` flag and the
    /// first caller's details and options, except that a joining add that keeps
    /// makes it keep). Keeping a registered torrent runs detached too, so a
    /// caller that stops waiting still keeps it.
    pub async fn add_link_with_details(
        &self,
        link: &Link,
        opts: AddOptions,
        details: TorrentDetails,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        if opts.temporary {
            return self.add_link_as_is(link, opts, details).await;
        }
        let (t, created) = self
            .add_link_joining(link, opts.clone(), details.clone(), true)
            .await?;
        if !t.is_temporary() {
            return Ok((t, created));
        }
        let engine = self.clone();
        let link = link.clone();
        tokio::spawn(async move {
            if engine.keep(&t).await {
                return Ok((t, created));
            }
            // Removed while idle before it could be kept: add it again, kept.
            let (t, created) = engine.add_link_as_is(&link, opts, details).await?;
            engine.keep(&t).await;
            Ok((t, created))
        })
        .await
        .map_err(|_| EngineError::Busy)?
    }

    /// As [`Engine::add_link_with_details`], but a registered torrent stays as
    /// it is: a temporary one is not kept.
    pub async fn add_link_as_is(
        &self,
        link: &Link,
        opts: AddOptions,
        details: TorrentDetails,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        self.add_link_joining(link, opts, details, false).await
    }

    /// Add `link`; `keep`: a magnet add this joins keeps what it registers.
    async fn add_link_joining(
        &self,
        link: &Link,
        opts: AddOptions,
        details: TorrentDetails,
        keep: bool,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        let Link::Magnet { info_hash, .. } = link else {
            return self.add_resolved(link, opts, details, None).await;
        };
        if let Some(t) = self.get(info_hash) {
            return Ok((t, false));
        }
        if self.is_stored(info_hash) {
            return self.torrent(info_hash).await.map(|t| (t, false));
        }
        let adding = {
            let mut adding = lock(&self.inner.adding);
            let entry = adding
                .entry(*info_hash)
                .or_insert_with(|| self.spawn_add(*info_hash, link.clone(), opts, details));
            if keep {
                entry.keep();
            }
            entry.task.clone()
        };
        adding.await.map_err(|e| e.duplicate())
    }

    /// Magnets whose metadata is being fetched.
    pub fn magnets_resolving(&self) -> usize {
        lock(&self.inner.adding).len()
    }

    /// Whether a magnet for `info_hash` is still fetching its metadata.
    pub fn is_resolving(&self, info_hash: &Id20) -> bool {
        lock(&self.inner.adding).contains_key(info_hash)
    }

    /// Start adding a magnet in its own task. Called with `adding` locked, so the
    /// task's removal of its entry always follows the insertion.
    fn spawn_add(
        &self,
        info_hash: Id20,
        link: Link,
        opts: AddOptions,
        details: TorrentDetails,
    ) -> adds::InFlight {
        use futures::FutureExt;
        let engine = self.clone();
        let started = Instant::now();
        let progress = Arc::new(adds::AddProgress::default());
        let counter = progress.clone();
        self.add_restarted(&info_hash);
        let task = tokio::spawn(async move {
            // Removes the entry on return, panic or abort alike, so a failed
            // add never leaves the hash joined to a dead task.
            let _entry = AddingEntry {
                engine: engine.clone(),
                info_hash,
                job: counter.clone(),
            };
            let result = tokio::select! {
                r = engine.add_resolved(&link, opts, details, Some(&counter)) => r,
                () = engine.inner.cancel.cancelled() => Err(EngineError::ShuttingDown),
            };
            if let Err(error) = &result
                && !matches!(error, EngineError::ShuttingDown)
            {
                engine.add_failed(info_hash, started, &counter, error.to_string());
            }
            let outcome = match &result {
                Ok(_) => Some(metrics::MAGNET_OK),
                Err(EngineError::ShuttingDown) => None,
                Err(EngineError::Metadata(why)) if why == METADATA_TIMED_OUT => {
                    Some(metrics::MAGNET_TIMEOUT)
                }
                Err(_) => Some(metrics::MAGNET_ERROR),
            };
            if let Some(outcome) = outcome {
                engine.inner.metrics.magnet_resolutions.inc(outcome);
            }
            // A joining add asked to keep it: done here, as its caller may
            // have stopped waiting.
            if let Ok((t, _)) = &result
                && counter.keep.load(std::sync::atomic::Ordering::SeqCst)
            {
                engine.keep(t).await;
            }
            result.map_err(Arc::new)
        });
        let abort = task.abort_handle();
        let joined = async move {
            task.await.unwrap_or_else(|e| {
                if e.is_panic() {
                    tracing::error!(info_hash = %info_hash.as_string(), "adding the torrent panicked");
                    Err(Arc::new(EngineError::Internal("adding the torrent panicked")))
                } else {
                    Err(Arc::new(EngineError::Cancelled))
                }
            })
        }
        .boxed()
        .shared();
        adds::InFlight::new(joined, started, progress, abort)
    }

    /// Resolve `link` (at most `metadata_timeout` for a magnet) and register it,
    /// reporting how far it got into `progress`.
    async fn add_resolved(
        &self,
        link: &Link,
        opts: AddOptions,
        details: TorrentDetails,
        progress: Option<&Arc<adds::AddProgress>>,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        // Discovery setup (DHT bind, tracker clients) counts toward the limit too.
        let (meta, warm) = tokio::time::timeout(
            self.inner.cfg.metadata_timeout,
            self.resolve_meta_counted(link, &opts, progress),
        )
        .await
        .map_err(|_| EngineError::Metadata(METADATA_TIMED_OUT.into()))??;
        if let Some(t) = self.get(&meta.info_hash) {
            return Ok((t, false));
        }
        let mut sources = self.sources(&meta.trackers, &opts, meta.private).await;
        // The lookup's peers, used first. A private torrent takes peers from
        // its trackers only, and the lookup may have reached some over the DHT or PEX.
        if !meta.private {
            sources.insert(0, Arc::new(warm));
        }
        let opts = AddOptions {
            peers: Vec::new(),
            sources,
            temporary: opts.temporary,
        };
        if !self.inner.persistent {
            return self.register(meta, opts, details).await;
        }
        // Once registration starts, a disconnected HTTP client must not cancel
        // the in-memory change or release the lock before the write completes.
        let engine = self.clone();
        tokio::spawn(async move {
            let lifecycle = engine.inner.wake.clone().lock_owned().await;
            let ih = meta.info_hash;
            if engine.is_stored(&ih) {
                return engine
                    .load_torrent(&ih, lifecycle)
                    .await
                    .map(|t| (t, false));
            }
            engine.register(meta, opts, details).await
        })
        .await
        .map_err(|_| EngineError::Busy)?
    }

    async fn register(
        &self,
        meta: Meta,
        opts: AddOptions,
        details: TorrentDetails,
    ) -> Result<(TorrentHandle, bool), EngineError> {
        let info_hash = meta.info_hash;
        match self.add_with_details(meta, opts, details) {
            Ok(t) => {
                self.persist_new(&t).await;
                Ok((t, true))
            }
            Err(EngineError::Exists) => self
                .get(&info_hash)
                .map(|t| (t, false))
                .ok_or(EngineError::Busy),
            Err(error) => Err(error),
        }
    }

    /// Add a torrent whose metadata is known and start fetching on demand.
    pub fn add(&self, meta: Meta, opts: AddOptions) -> Result<TorrentHandle, EngineError> {
        self.add_with_details(meta, opts, TorrentDetails::default())
    }

    fn add_with_details(
        &self,
        meta: Meta,
        opts: AddOptions,
        details: TorrentDetails,
    ) -> Result<TorrentHandle, EngineError> {
        if self.inner.cancel.is_cancelled() {
            return Err(EngineError::ShuttingDown);
        }
        let meta = Arc::new(meta);
        let ih = meta.info_hash;
        let temporary = Arc::new(AtomicBool::new(opts.temporary));
        let mut registry = self.registry_mut();
        if registry.contains_key(&ih) {
            return Err(EngineError::Exists);
        }
        // R3: the cap holds at least 4 pieces of every torrent, within the ceiling.
        let piece_len = meta.geometry.piece_len() as u64;
        let limit = self.inner.cfg.payload_ceiling();
        if piece_len * 4 > limit {
            return Err(EngineError::PieceTooLarge { piece_len, limit });
        }
        let cap = self.payload_cap(&registry, piece_len);
        let mut sched = self.inner.cfg.sched.clone();
        sched.cap_bytes = cap;

        let (tx, rx) = mpsc::channel(INBOX);
        let counters = Arc::new(TorrentCounters {
            engine: self.inner.metrics.clone(),
            peer_cap: AtomicUsize::new(self.inner.cfg.peer_target),
            replace_dials: AtomicUsize::new(self.inner.cfg.replace_dials),
            ..TorrentCounters::default()
        });
        let banned = Arc::new(std::sync::Mutex::new(banlist::BanList::default()));
        let poke = Arc::new(Notify::new());
        let cancel = self.inner.cancel.child_token();
        let (activity_tx, activity_rx) = watch::channel(Some(cancel.child_token()));
        let (closed_tx, closed_rx) = mpsc::channel(1024);
        let (swarm, learned) = ext::Swarm::new(meta.clone(), self.inner.port);
        let seed = supervisor::ActorSeed {
            meta: meta.clone(),
            pool: self.inner.pool.clone(),
            clock: self.inner.clock.clone(),
            hash: self.inner.hash.clone(),
            tx: tx.clone(),
            counters: counters.clone(),
            peer_target: self.inner.cfg.peer_target,
            banned: banned.clone(),
            poke: poke.clone(),
            cancel: cancel.clone(),
            activity: activity_tx,
            network_changes: self.inner.network_changes.subscribe(),
            sched,
            pause_after: self.inner.cfg.pause_after.as_micros() as u64,
            sleep_after: self
                .inner
                .cfg
                .sleep_after
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX - 1),
            keep_warm: self
                .inner
                .cfg
                .keep_warm
                .as_micros()
                .try_into()
                .unwrap_or(u64::MAX - 1),
            closed: closed_tx,
            uploads: self.inner.uploads.clone(),
            swarm,
            limits: self.inner.limits.clone(),
        };
        let (actor, shared) = seed.build(0);

        let mut sources = opts.sources;
        if !opts.peers.is_empty() {
            sources.push(Arc::new(ManualSource::new(opts.peers)));
        }
        let transfer = Arc::new(TorrentTransfer {
            counters: counters.clone(),
            total_len: meta.geometry.total_len(),
            piece_len: meta.geometry.piece_len() as u64,
        });
        let connector = tokio::spawn(connect(
            Connector {
                info_hash: ih,
                private: meta.private,
                transfer,
                peer_id: self.inner.cfg.peer_id,
                port: self.inner.port,
                sources,
                dialer: self.inner.dialer.clone(),
                tx: tx.clone(),
                counters: counters.clone(),
                dials: self.inner.cfg.dial_concurrency,
                store: self.inner.persistent.then(|| self.inner.store.clone()),
                temporary: temporary.clone(),
                banned: banned.clone(),
                blocklist: self.inner.blocklist.clone(),
                poke,
                cancel: cancel.clone(),
                activity: activity_rx,
                learned,
                reannounce: self.inner.reannounce.subscribe(),
            },
            closed_rx,
        ));

        let handle = TorrentHandle {
            inner: Arc::new(TorrentInner {
                meta,
                details: std::sync::Mutex::new(details),
                shared: RwLock::new(shared),
                failed: std::sync::Mutex::new(None),
                ctl: tx,
                counters,
                next_reader: AtomicU64::new(1),
                closing: AtomicBool::new(false),
                banned,
                peer_target: self.inner.cfg.peer_target,
                clock: self.inner.clock.clone(),
                cancel,
                tasks: std::sync::Mutex::new(Vec::new()),
                streams: std::sync::Mutex::new(Vec::new()),
                prebuffers: std::sync::Mutex::new(Vec::new()),
                min_window: self.inner.cfg.sched.min_window,
                engine: Arc::downgrade(&self.inner),
                temporary,
                added_at: persist::unix_now(),
                prebuffer_lease: self
                    .inner
                    .cfg
                    .prebuffer_lease
                    .as_micros()
                    .try_into()
                    .unwrap_or(Tick::MAX / 2),
            }),
        };
        let actor = tokio::spawn(supervisor::supervise(
            seed,
            actor,
            rx,
            Arc::downgrade(&handle.inner),
        ));
        *lock(&handle.inner.tasks) = vec![actor, connector];
        registry.insert(ih, handle.clone());
        Ok(handle)
    }

    /// The payload cap for `registry` plus a torrent with `piece_len` pieces
    /// (0: none): `cache_bytes`, raised to hold 4 pieces of each, or the cache
    /// burst's cap while that is higher. Applies it to the pool and wakes every
    /// registered torrent when it changed, so removing a large-piece torrent
    /// lowers it again. A lower cap goes no further than what is charged; the
    /// burst controller's ticks take it the rest of the way
    /// ([`burst::Controller::set_base`]). Returns the pool's cap.
    fn payload_cap(&self, registry: &HashMap<Id20, TorrentHandle>, piece_len: u64) -> u64 {
        let largest = registry
            .values()
            .map(|t| t.meta().geometry.piece_len() as u64)
            .fold(piece_len, u64::max);
        let base = self.inner.cfg.cache_bytes.max(largest * 4);
        let (cap, applied) = lock(&self.inner.burst).set_base(base, &self.inner.pool);
        if applied == burst::Applied::Changed {
            if base > self.inner.cfg.cache_bytes {
                tracing::warn!(cap = base, "memory cap raised to hold 4 pieces");
            }
            burst::wake(registry.values());
        }
        cap
    }

    /// Remove a torrent: end its streams, close its peers, free its memory, and
    /// forget it in the store.
    pub async fn remove(&self, info_hash: &Id20) -> Result<(), EngineError> {
        if !self.inner.persistent {
            return self.remove_torrent(info_hash).await;
        }
        let engine = self.clone();
        let ih = *info_hash;
        tokio::spawn(async move { engine.remove_torrent(&ih).await })
            .await
            .map_err(|_| EngineError::Busy)?
    }

    async fn remove_torrent(&self, info_hash: &Id20) -> Result<(), EngineError> {
        let _lifecycle = self.inner.wake.lock().await;
        let stored = self.is_stored(info_hash);
        if !stored && self.get(info_hash).is_none() {
            return Err(EngineError::NotFound);
        }
        if stored {
            self.unstore(*info_hash).await?;
            self.forget_record(info_hash);
        }
        let handle = {
            let mut registry = self.registry_mut();
            let handle = registry.remove(info_hash);
            if handle.is_some() {
                self.payload_cap(&registry, 0);
            }
            handle
        };
        if let Some(handle) = handle {
            handle.stop().await;
        }
        if self.inner.persistent {
            self.forget_known_peers(*info_hash).await;
        }
        Ok(())
    }

    /// Stop every torrent, then the engine's own tasks.
    pub async fn shutdown(&self) {
        if self.inner.persistent {
            self.sample_resume();
        }
        self.inner.cancel.cancel();
        if self.inner.persistent {
            self.persist_pending().await;
        }
        let all: Vec<TorrentHandle> = self.registry_mut().drain().map(|(_, t)| t).collect();
        // Together: each may wait briefly on its trackers (`stopped`).
        futures::future::join_all(all.iter().map(TorrentHandle::stop)).await;
        self.save_dht_nodes().await;
        self.inner.trackers.lock().await.take();
        // Dropping the last handle stops the DHT and LSD (torrents' connectors
        // are gone).
        drop(
            self.inner
                .dht
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
        drop(lock(&self.inner.lsd).take());
        let sweeper = self
            .inner
            .sweeper
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(s) = sweeper {
            let _ = s.await;
        }
        // Cancelled above, they delete their mappings meanwhile; bounded in
        // case a gateway exchange was under way.
        let mappers = std::mem::take(&mut *lock(&self.inner.mappers));
        let _ = tokio::time::timeout(MAPPING_RELEASE, futures::future::join_all(mappers)).await;
    }
}

struct TorrentInner {
    meta: Arc<Meta>,
    details: std::sync::Mutex<TorrentDetails>,
    /// The current actor's piece table; replaced when the actor is restarted.
    shared: RwLock<Arc<TorrentShared>>,
    /// Why the torrent failed (its actor panicked too often): it serves nothing.
    failed: std::sync::Mutex<Option<String>>,
    ctl: mpsc::Sender<ActorMsg>,
    counters: Arc<TorrentCounters>,
    next_reader: AtomicU64,
    /// Set when removal starts; `open` refuses from then on.
    closing: AtomicBool,
    /// Peers banned for bad data ([`banlist`]).
    banned: Arc<std::sync::Mutex<banlist::BanList>>,
    peer_target: usize,
    clock: Arc<MonoClock>,
    cancel: CancellationToken,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// Open streams, for [`TorrentHandle::status`]; dead entries are pruned there.
    streams: std::sync::Mutex<Vec<StreamEntry>>,
    /// Prebuffer sessions, at most one per file (lock before `streams`).
    prebuffers: std::sync::Mutex<Vec<prebuffer::Session>>,
    /// The scheduler's smallest readahead: the prebuffer target bound until the
    /// actor reports a reader's actual window.
    min_window: u64,
    /// Prebuffer lease in clock ticks.
    prebuffer_lease: Tick,
    /// The engine, for its cache burst: whether a prebuffer's cache can grow
    /// any further ([`PrebufferStatus::memory_limited`]).
    engine: std::sync::Weak<EngineInner>,
    /// Added to play without keeping ([`AddOptions::temporary`]): not in the
    /// store, and removed once idle. Cleared (under `wake`) when an add keeps it.
    /// Shared with the connector, which saves no known peers while it is set.
    temporary: Arc<AtomicBool>,
    /// When this process registered the torrent, in Unix seconds.
    added_at: u64,
}

impl TorrentInner {
    fn shared(&self) -> Arc<TorrentShared> {
        self.shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Why streams are refused: the torrent failed, or it is going away.
    fn refusal(&self) -> Option<EngineError> {
        if lock(&self.failed).is_some() {
            return Some(supervisor::FAILED);
        }
        (self.cancel.is_cancelled() || self.closing.load(Ordering::SeqCst))
            .then_some(EngineError::ShuttingDown)
    }

    /// A new reader id, unless streams are refused. The id is taken before the
    /// refusal is read, and an idle unload sets `closing` before it reads the id
    /// counter again (both SeqCst), so either the open is refused or the unload
    /// sees it and keeps the torrent.
    fn claim_reader(&self) -> Result<ReaderId, EngineError> {
        let id = ReaderId(self.next_reader.fetch_add(1, Ordering::SeqCst));
        match self.refusal() {
            Some(refused) => Err(refused),
            None => Ok(id),
        }
    }
}

struct StreamEntry {
    id: ReaderId,
    file: FileIdx,
    start: u64,
    end: u64,
    opened: Tick,
    state: std::sync::Weak<ReaderState>,
    track_resume: bool,
}

/// What one open stream is doing.
#[derive(Clone, Debug)]
pub struct StreamStatus {
    pub id: ReaderId,
    pub file: FileIdx,
    /// File-relative byte range the stream covers (`end` exclusive).
    pub start: u64,
    pub end: u64,
    /// File-relative offset of the next byte the stream yields.
    pub pos: u64,
    /// Bytes handed to the player so far.
    pub served: u64,
    /// Time since the stream opened.
    pub age: Duration,
    /// The stream waits for a piece and has for this long.
    pub waiting: Option<Duration>,
    /// The player stopped reading (the actor paused the stream).
    pub paused: bool,
    /// Whether the download keeps up with playback (judged about once a second).
    pub health: StreamHealth,
    /// Media bitrate estimate in bytes/s: probed from the container, else the
    /// sampled playback rate.
    pub needed_bps: Option<u64>,
    /// Torrent download rate the verdict used, bytes/s.
    pub download_bps: u64,
    /// A prebuffer session ([`TorrentHandle::prebuffer`]), not a player.
    pub prebuffer: bool,
}

/// A snapshot of one torrent, cheap enough to take every second.
#[derive(Clone, Debug)]
pub struct TorrentStatus {
    pub info_hash: Id20,
    pub name: String,
    pub peers: usize,
    pub connected_seeders: usize,
    /// Peer addresses discovery has named so far, connected or not.
    pub known_peers: usize,
    pub asleep: bool,
    pub peer_target: usize,
    pub bytes_received: u64,
    pub bytes_sent: u64,
    pub dup_bytes: u64,
    pub pieces_verified: u64,
    pub pieces_failed: u64,
    /// Verified pieces in memory now, of `pieces_total`.
    pub pieces_resident: u32,
    pub pieces_total: u32,
    /// The worst health of the open streams that are not paused (Unknown when none).
    pub health: StreamHealth,
    pub streams: Vec<StreamStatus>,
    /// Set when the torrent failed (its actor kept panicking): it serves nothing
    /// until removed and added again.
    pub error: Option<String>,
}

/// One torrent. Cheap to clone.
#[derive(Clone)]
pub struct TorrentHandle {
    inner: Arc<TorrentInner>,
}

impl TorrentHandle {
    pub fn meta(&self) -> &Arc<Meta> {
        &self.inner.meta
    }

    pub fn info_hash(&self) -> Id20 {
        self.inner.meta.info_hash
    }

    /// Connected peers this torrent aims for.
    pub fn peer_target(&self) -> usize {
        self.inner.peer_target
    }

    /// Live counters (no actor hop).
    pub fn counters(&self) -> &TorrentCounters {
        &self.inner.counters
    }

    /// Why the torrent failed (its actor kept panicking), if it did: it serves
    /// nothing until removed and added again.
    pub fn failure(&self) -> Option<String> {
        lock(&self.inner.failed).clone()
    }

    /// A snapshot of the torrent and its open streams.
    pub fn status(&self) -> TorrentStatus {
        let c = &self.inner.counters;
        let meta = &self.inner.meta;
        let total = meta.geometry.num_pieces();
        let resident = self.inner.shared().verified_count();
        let streams = self.stream_statuses();
        TorrentStatus {
            // A paused stream keeps its last verdict in its own status, but nothing
            // is playing there: it does not mark the torrent slow.
            health: streams
                .iter()
                .filter(|s| !s.paused)
                .map(|s| s.health)
                .max()
                .unwrap_or_default(),
            info_hash: meta.info_hash,
            name: meta.name.clone(),
            peers: c.peers.load(Ordering::Relaxed),
            connected_seeders: c.connected_seeders.load(Ordering::Relaxed),
            known_peers: c.known_peers.load(Ordering::Relaxed),
            asleep: c.asleep.load(Ordering::Acquire),
            peer_target: self.inner.peer_target,
            bytes_received: c.bytes_received.load(Ordering::Relaxed),
            bytes_sent: c.bytes_sent.load(Ordering::Relaxed),
            dup_bytes: c.dup_bytes.load(Ordering::Relaxed),
            pieces_verified: c.pieces_verified.load(Ordering::Relaxed),
            pieces_failed: c.pieces_failed.load(Ordering::Relaxed),
            pieces_resident: resident,
            pieces_total: total,
            streams,
            error: self.failure(),
        }
    }

    /// Snapshot the open readers without scanning the piece table.
    pub fn stream_statuses(&self) -> Vec<StreamStatus> {
        self.snapshot_streams(false)
    }

    fn snapshot_streams(&self, resume_only: bool) -> Vec<StreamStatus> {
        let meta = &self.inner.meta;
        let now = self.inner.clock.now();
        let since = |t: Tick| Duration::from_micros(now.saturating_sub(t));
        let mut streams = Vec::new();
        lock(&self.inner.streams).retain(|e| {
            let Some(st) = e.state.upgrade() else {
                return false;
            };
            if st.prebuffer && st.is_gone() {
                return false;
            }
            if resume_only && !e.track_resume {
                return true;
            }
            let base = meta.file(e.file).map_or(0, |f| f.offset);
            let waiting = st.waiting_since.load(Ordering::Acquire);
            streams.push(StreamStatus {
                id: e.id,
                file: e.file,
                start: e.start,
                end: e.end,
                pos: st.pos.load(Ordering::Acquire).saturating_sub(base),
                served: st.served.load(Ordering::Relaxed),
                age: since(e.opened),
                waiting: (waiting != 0).then(|| since(waiting)),
                paused: st.paused.load(Ordering::Acquire),
                health: st.health(),
                needed_bps: Some(st.needed_bps.load(Ordering::Relaxed)).filter(|&n| n > 0),
                download_bps: st.download_bps.load(Ordering::Relaxed),
                prebuffer: st.prebuffer,
            });
            true
        });
        streams
    }

    /// Asleep, with no stream or prebuffer alive, and not failed: nothing would
    /// notice it unloaded. A stream counts until its reader is dropped (so a
    /// paused player keeps the torrent), a prebuffer until its lease ends.
    pub(crate) fn is_idle(&self) -> bool {
        let inner = &self.inner;
        inner.counters.asleep.load(Ordering::Acquire)
            && lock(&inner.failed).is_none()
            && lock(&inner.streams).iter().all(|e| {
                e.state
                    .upgrade()
                    .is_none_or(|st| st.prebuffer && st.is_gone())
            })
    }

    /// Whether the torrent was added to play without keeping
    /// ([`AddOptions::temporary`]): it is not stored and goes once idle.
    pub fn is_temporary(&self) -> bool {
        self.inner.temporary.load(Ordering::SeqCst)
    }

    /// Count a use that opens no stream yet (a play link handed out): the
    /// idle unload and the temporary sweep start their wait again.
    pub fn touch(&self) {
        self.inner.next_reader.fetch_add(1, Ordering::SeqCst);
    }

    /// Streams and prebuffers opened so far (a reader id counter).
    pub(crate) fn opened(&self) -> u64 {
        self.inner.next_reader.load(Ordering::SeqCst)
    }

    /// Whether piece `p` is verified and in memory.
    pub fn has_piece(&self, p: seedpipe_types::PieceIdx) -> bool {
        self.inner.shared().has(p)
    }

    /// Read MKV track metadata without a media process. Reuse resident bytes and
    /// request bounded ranges if playback has already released the header.
    pub async fn probe_tracks(&self, file: FileIdx) -> ProbedTracks {
        let Some(meta) = self.inner.meta.file(file) else {
            return ProbedTracks::Absent;
        };
        let len = meta.len;
        let mut fetched: Vec<(u64, Vec<u8>)> = Vec::new();
        loop {
            let mut missing = None;
            let result = container::matroska_playback_tracks(len, &mut |off, out| {
                for (start, bytes) in &fetched {
                    if let Some(data) = off
                        .checked_sub(*start)
                        .and_then(|offset| bytes.get(offset as usize..))
                        .and_then(|tail| tail.get(..out.len()))
                    {
                        out.copy_from_slice(data);
                        return out.len();
                    }
                }
                let resident = self.copy_resident(file, off, out);
                if resident < out.len() {
                    missing = Some((off, out.len()));
                }
                resident
            });
            if result != ProbedTracks::Later || fetched.len() == 4 {
                return result;
            }
            let Some((offset, size)) = missing else {
                return result;
            };
            let end = offset.saturating_add(size.max(64 << 10) as u64).min(len);
            let Ok(mut reader) = self.open_conversion_range(file, offset, end) else {
                return result;
            };
            let mut bytes = Vec::with_capacity((end - offset) as usize);
            while let Some(Ok(chunk)) = reader.next().await {
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() < size {
                return result;
            }
            fetched.push((offset, bytes));
        }
    }

    /// Copy bytes of `file` from file-relative `off` into `buf`, only from pieces
    /// already verified in memory: never fetches. Returns how many were copied,
    /// stopping at the first piece not in memory or at the end of the file.
    pub(crate) fn copy_resident(&self, file: FileIdx, off: u64, buf: &mut [u8]) -> usize {
        let Some(f) = self.inner.meta.file(file) else {
            return 0;
        };
        let geom = &self.inner.meta.geometry;
        let shared = self.inner.shared();
        let want = f.len.saturating_sub(off).min(buf.len() as u64) as usize;
        let mut done = 0;
        while done < want {
            let pos = f.offset + off + done as u64;
            let Some(piece) = geom.piece_at(pos) else {
                break;
            };
            let Some(v) = shared.get(piece) else { break };
            let in_piece = (pos - geom.piece_range(piece).start) as u32;
            let max = u32::try_from(want - done).unwrap_or(u32::MAX);
            let frame = v.slice(in_piece, max);
            if frame.is_empty() {
                break;
            }
            let n = frame.len().min(want - done);
            buf[done..done + n].copy_from_slice(&frame[..n]);
            done += n;
        }
        done
    }

    /// Stream bytes `start..` of `file` (file-relative offsets) to its end.
    pub fn open(&self, file: FileIdx, start: u64) -> Result<FileReader, EngineError> {
        let len = self
            .inner
            .meta
            .file(file)
            .ok_or(EngineError::NoSuchFile)?
            .len;
        self.open_range(file, start, len)
    }

    /// Stream bytes `start..end` of `file` (file-relative, `end` exclusive).
    pub fn open_range(
        &self,
        file: FileIdx,
        start: u64,
        end: u64,
    ) -> Result<FileReader, EngineError> {
        self.open_file_range(file, start, end, true)
    }

    /// The converter can read ahead of the browser. Its reads are visible to
    /// the scheduler and status API, but the browser supplies resume times.
    pub fn open_conversion_range(
        &self,
        file: FileIdx,
        start: u64,
        end: u64,
    ) -> Result<FileReader, EngineError> {
        self.open_file_range(file, start, end, false)
    }

    fn open_file_range(
        &self,
        file: FileIdx,
        start: u64,
        end: u64,
        track_resume: bool,
    ) -> Result<FileReader, EngineError> {
        let f = self.inner.meta.file(file).ok_or(EngineError::NoSuchFile)?;
        if start > end || end > f.len {
            return Err(EngineError::BadRange);
        }
        let id = self.inner.claim_reader()?;
        let state = Arc::new(ReaderState::new(
            file,
            f.offset + end,
            self.inner.clock.now(),
            false,
        ));
        let pos = f.offset + start;
        self.inner
            .ctl
            .try_send(ActorMsg::ReaderOpen {
                id,
                file,
                pos,
                state: state.clone(),
            })
            .map_err(|_| EngineError::Busy)?;
        {
            let mut streams = lock(&self.inner.streams);
            streams.retain(|e| e.state.strong_count() > 0);
            streams.push(StreamEntry {
                id,
                file,
                start,
                end,
                opened: self.inner.clock.now(),
                state: Arc::downgrade(&state),
                track_resume,
            });
        }
        self.inner
            .counters
            .engine
            .stream_opens
            .inc(metrics::STREAM_PLAYER);
        tracing::info!(
            torrent = %self.inner.meta.name,
            stream = id.0,
            file = file.0,
            start,
            end,
            "stream opened"
        );
        Ok(FileReader::new(
            id,
            self.inner.shared(),
            self.inner.meta.geometry.clone(),
            self.inner.ctl.clone(),
            state,
            self.inner.clock.clone(),
            self.inner.counters.engine.clone(),
            pos,
            f.offset + end,
        ))
    }

    /// Make the actor panic, to test the supervisor.
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)]
    pub fn inject_actor_panic(&self) {
        let _ = self.inner.ctl.try_send(ActorMsg::Panic);
    }

    async fn stop(&self) {
        // Refuse new readers first: one opened after the actor stopped would never
        // be told the torrent is gone.
        self.inner.closing.store(true, Ordering::Release);
        let (tx, rx) = oneshot::channel();
        if self.inner.ctl.send(ActorMsg::Shutdown(tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
        self.inner.cancel.cancel();
        let tasks: Vec<JoinHandle<()>> = std::mem::take(
            &mut *self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for t in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(3), t).await;
        }
    }
}

/// What a torrent transferred, for its tracker announces.
struct TorrentTransfer {
    counters: Arc<TorrentCounters>,
    total_len: u64,
    piece_len: u64,
}

impl TransferStats for TorrentTransfer {
    /// `left` counts what is not verified in memory now: a streaming torrent
    /// never completes, and its cache comes and goes.
    fn transfer(&self) -> Transfer {
        let c = &self.counters;
        let resident = c.pieces_resident.load(Ordering::Relaxed) as u64;
        Transfer {
            uploaded: c.bytes_sent.load(Ordering::Relaxed),
            downloaded: c.bytes_received.load(Ordering::Relaxed),
            left: self
                .total_len
                .saturating_sub(resident.saturating_mul(self.piece_len)),
        }
    }
}

struct Connector {
    info_hash: Id20,
    /// BEP 27: its tracker is asked at its own interval only.
    private: bool,
    transfer: Arc<TorrentTransfer>,
    peer_id: Id20,
    port: u16,
    sources: Vec<Arc<dyn PeerSource>>,
    dialer: Arc<Dialer>,
    tx: mpsc::Sender<ActorMsg>,
    counters: Arc<TorrentCounters>,
    dials: usize,
    /// Where peers that held a connection are remembered across restarts.
    store: Option<Arc<dyn MetaStore>>,
    /// The torrent's [`TorrentInner::temporary`]: nothing is saved while set.
    temporary: Arc<AtomicBool>,
    banned: Arc<std::sync::Mutex<banlist::BanList>>,
    blocklist: Option<Arc<blocklist::PeerBlocklist>>,
    /// The scheduler's `Discover`: a stream is starving.
    poke: Arc<Notify>,
    cancel: CancellationToken,
    activity: watch::Receiver<Option<CancellationToken>>,
    /// Peers named over PEX by this torrent's peers (BEP 11), to vet and dial.
    learned: mpsc::Receiver<(SocketAddr, u8)>,
    /// The local addresses changed ([`Engine::reannounce`]).
    reannounce: watch::Receiver<()>,
}

/// The [`EngineError::Metadata`] reason when a magnet's metadata did not arrive
/// within `metadata_timeout`.
const METADATA_TIMED_OUT: &str = "timed out";

/// A dial this old no longer holds one of the dial slots while the torrent has few
/// peers ([`dial_room`]): most addresses never answer, and a near peer is connected
/// long before.
const LATE_DIAL: Duration = Duration::from_millis(500);

/// How many dials a torrent with `peers` peers may start now, at `limit` concurrent
/// ones, while those `started` are in progress. With few peers (less than half the
/// limit, or half the `cap` of peers it wants if that is more) late ones do not
/// count, up to twice the limit in all. The second value is when the next dial
/// turns late, if that makes room.
///
/// Half the limit alone was 8 peers on TV (16 dials at once): from there on
/// every address that never answers held its slot for the whole probe, and
/// with five of six DHT addresses dead a 40-peer target filled at under two
/// peers a second while a player waited.
fn dial_room(
    limit: usize,
    peers: usize,
    cap: usize,
    started: impl ExactSizeIterator<Item = std::time::Instant>,
    now: std::time::Instant,
) -> (usize, Option<std::time::Instant>) {
    let all = started.len();
    if peers >= limit.div_ceil(2).max(cap / 2) {
        return (limit.saturating_sub(all), None);
    }
    let (mut fresh, mut next) = (0, None);
    for late in started.map(|at| at + LATE_DIAL).filter(|&late| late > now) {
        fresh += 1;
        next = Some(next.map_or(late, |next: std::time::Instant| next.min(late)));
    }
    let spare = limit.saturating_mul(2).saturating_sub(all);
    (
        limit.saturating_sub(fresh).min(spare),
        next.filter(|_| spare > 0),
    )
}

/// How long to wait for `addr` to answer a dial: `waiting` addresses could
/// use one of the `room` dial slots now. While some are left over, a first try
/// at an address nobody has reached (`fresh`) gives up soon: most are stale DHT
/// values, and each holds a dial slot while it waits. With nothing left over a
/// long dial costs nobody a slot.
fn dial_patience(waiting: usize, room: usize, fresh: bool) -> Patience {
    if waiting <= room {
        Patience::Long
    } else if fresh {
        Patience::Probe
    } else {
        Patience::Full
    }
}

/// The longest redial backoff of an address whose [`Patience::Long`] dial
/// timed out: with so few addresses, a lost answer is worth asking again soon.
const SCARCE_BACKOFF: Duration = Duration::from_secs(4);
/// [`SCARCE_BACKOFF`] holds for an address's first this many failures in a
/// row; after that it backs off in full, so a dead one stops being redialled
/// every few seconds.
const SCARCE_TRIES: u32 = 5;

/// How many of the book's addresses could use a dial slot: all that are not
/// live, being dialled or refused (`banned`), whether their backoff has ended
/// or not. Counting only those due now would call a big swarm scarce whenever
/// its backoffs end a few at a time.
fn dial_waiting(
    book: &PeerBook,
    live: &HashMap<SocketAddr, std::time::Instant>,
    dialing: &HashMap<SocketAddr, std::time::Instant>,
    banned: usize,
) -> usize {
    let busy = live.keys().chain(dialing.keys());
    let busy = busy.filter(|&&addr| book.contains(addr)).count();
    book.len().saturating_sub(busy + banned)
}

/// The longest backoff of a dial that failed with `why` after `failures`
/// failures in a row; `None` for the usual one (up to 60 s).
fn failure_cap(patience: Patience, why: &str, failures: u32) -> Option<Duration> {
    (patience == Patience::Long && why == "connect timeout" && failures < SCARCE_TRIES)
        .then_some(SCARCE_BACKOFF)
}

/// Candidate peers remembered per torrent.
const BOOK_CAPACITY: usize = 2000;
/// A peer dropped as slow is not dialled again for this long.
const SLOW_BACKOFF: Duration = Duration::from_secs(600);
/// The store key of the DHT's saved node id and routing table nodes.
const DHT_NODES_KEY: &str = "dht/nodes";
/// At most one discovery restart per this long (DESIGN §10: re-announce ≤ 1/30 s).
const POKE_EVERY: Duration = Duration::from_secs(30);
/// How long shutdown waits for the port-mapping tasks to delete their
/// mappings: their own two-second limit, and a little more.
const MAPPING_RELEASE: Duration = Duration::from_secs(3);
/// A network change waits this long for the rest of its burst (a host's
/// connectivity callbacks, the route and the address polls) before re-announcing.
const REANNOUNCE_SETTLE: Duration = Duration::from_secs(1);

/// When a network change re-announces: a burst of changes makes one round, and
/// rounds are at least [`POKE_EVERY`] apart. A change inside that window is
/// announced when it ends, so the last address still reaches the swarm.
#[derive(Default)]
struct ReannounceDue {
    last: Option<tokio::time::Instant>,
    due: Option<tokio::time::Instant>,
}

impl ReannounceDue {
    /// A change was seen at `now`.
    fn changed(&mut self, now: tokio::time::Instant) {
        let earliest = self.last.map_or(now, |t| t + POKE_EVERY);
        self.due
            .get_or_insert((now + REANNOUNCE_SETTLE).max(earliest));
    }

    /// Until the next round; not polled while none is due.
    fn wait(&self) -> tokio::time::Sleep {
        tokio::time::sleep_until(self.due.unwrap_or_else(tokio::time::Instant::now))
    }

    /// The round that was due runs at `now`.
    fn fired(&mut self, now: tokio::time::Instant) {
        self.due = None;
        self.last = Some(now);
    }
}

/// A connection that lasts this long resets the peer's redial backoff.
const GOOD_CONNECTION: Duration = Duration::from_secs(30);
/// A connection that lasts this long makes the peer known: dialled first next start.
const KNOWN_AFTER: Duration = Duration::from_secs(10);
/// Known peers are saved at most this often (and when the torrent sleeps or stops).
const SAVE_KNOWN_EVERY: Duration = Duration::from_secs(60);

async fn load_known(store: Option<Arc<dyn MetaStore>>, info_hash: Id20) -> known_peers::KnownPeers {
    let Some(store) = store else {
        return known_peers::KnownPeers::default();
    };
    let read = tokio::task::spawn_blocking(move || store.get_value(&known_peers::key(&info_hash)));
    match read.await {
        Ok(Ok(Some(bytes))) => known_peers::KnownPeers::decode(&bytes),
        Ok(Err(error)) => {
            tracing::debug!(%error, "could not read known peers");
            known_peers::KnownPeers::default()
        }
        _ => known_peers::KnownPeers::default(),
    }
}

/// Save the known peers if they changed, leaving out banned ones. `wait`: block
/// until written (at most a second; on sleep and stop). Otherwise the write runs on
/// its own so the dial loop never waits on the disk. A failed save is retried later.
async fn save_known(c: &Connector, known: &mut known_peers::KnownPeers, wait: bool) {
    let Some(store) = c.store.clone() else { return };
    // A temporary torrent leaves nothing behind; its changes wait, so they
    // are saved once an add keeps it.
    if c.temporary.load(Ordering::SeqCst) {
        return;
    }
    let (info_hash, banned) = (c.info_hash, &c.banned);
    {
        let banned = banned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.retain(|addr| !banned.refuses(addr, true));
    }
    if !known.take_changed() {
        return;
    }
    let bytes = known.encode();
    let write =
        tokio::task::spawn_blocking(move || store.put_value(&known_peers::key(&info_hash), &bytes));
    if !wait {
        // Not retried if this fails: the next change saves again.
        return;
    }
    match tokio::time::timeout(Duration::from_secs(1), write).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => {
            tracing::debug!(%error, "could not save known peers");
            known.mark_changed();
        }
        _ => known.mark_changed(),
    }
}

/// Keep the torrent near its peer target: dial discovered peers, and redial ones
/// that failed or dropped, with the `PeerBook` backoff (1 s doubling to 60 s, or
/// to [`SCARCE_BACKOFF`] after a [`Patience::Long`] dial timed out).
async fn connect(mut c: Connector, mut closed: mpsc::Receiver<(SocketAddr, actor::CloseNote)>) {
    let ctx = SourceCtx {
        peer_id: c.peer_id,
        port: c.port,
        stats: Some(c.transfer.clone()),
    };
    let local = Handshake::new(c.info_hash, c.peer_id, CAPS);
    let mut active = c.activity.borrow_and_update().clone();
    let blocklist = c.blocklist.clone();
    if let Some(list) = &blocklist {
        list.load().await;
    }
    let blocked = |addr: SocketAddr| {
        blocklist
            .as_ref()
            .is_some_and(|list| list.blocks(addr.ip(), crate::metrics::OUTBOUND))
    };
    let mut addrs = discover(c.info_hash, ctx.clone(), &c.sources);
    let mut discovering = true;
    let mut book = PeerBook::new(BOOK_CAPACITY);
    // Peers that held a connection last time are dialled first, most recent first.
    let mut known = load_known(c.store.clone(), c.info_hash).await;
    {
        let now = std::time::Instant::now();
        // The metadata lookup's peers answered moments ago: ahead of known peers.
        let seeds = c.sources.iter().flat_map(|source| source.seeds()).copied();
        let seeds = seeds.map(|addr| (addr, Origin::Lookup));
        let known_ones = known.iter().map(|addr| (addr, Origin::Known));
        for (i, (addr, origin)) in seeds.chain(known_ones).enumerate() {
            if !blocked(addr) && book.add_from(addr, origin) {
                let when = now.checked_sub(Duration::from_millis(i as u64));
                book.record_success(addr, when.unwrap_or(now));
                book.set_route(addr, known.route(addr));
            }
        }
        for &addr in c.sources.iter().flat_map(|source| source.failed()) {
            if !blocked(addr) && book.add_from(addr, Origin::Lookup) {
                book.record_failure(addr, now);
            }
        }
    }
    // Live peers already counted as known (they lasted KNOWN_AFTER).
    let mut noted: HashSet<SocketAddr> = HashSet::new();
    let mut last_save = std::time::Instant::now();
    // Addresses handed to the actor (with when), and dials in progress.
    let mut live: HashMap<SocketAddr, std::time::Instant> = HashMap::new();
    // The metadata lookup's connections go on as this torrent's first peers.
    // Asleep, it has no use for them.
    let warm = c.sources.iter().flat_map(|s| s.take_connected());
    let mut warm: Vec<_> = warm.filter(|_| active.is_some()).collect();
    if let Some(phase) = active.clone() {
        warm.retain(|&(addr, _)| !blocked(addr));
        let now = std::time::Instant::now();
        live.extend(warm.iter().map(|&(addr, _)| (addr, now)));
        let encrypted = warm.iter().filter(|(_, c)| c.dialled_encrypted()).count();
        let totals = &c.counters.engine.encrypted_peers;
        (0..encrypted).for_each(|_| totals.inc(crate::metrics::OUTBOUND));
        tracing::debug!(
            peers = warm.len(),
            encrypted,
            "taking over the metadata lookup's peers"
        );
        let tx = c.tx.clone();
        tokio::spawn(async move {
            for (addr, conn) in warm {
                let activity = Some(phase.clone());
                let peer = ActorMsg::NewPeer {
                    conn,
                    addr,
                    activity,
                };
                if tx.send(peer).await.is_err() {
                    return;
                }
            }
        });
    }
    let mut dialing: HashMap<SocketAddr, std::time::Instant> = HashMap::new();
    // When a dial in progress turns late and so makes room for another.
    let mut late_at: Option<std::time::Instant> = None;
    // Closed (or refused) before its dial reported done: applied when done arrives.
    let mut closed_early: HashSet<SocketAddr> = HashSet::new();
    let done_capacity = c
        .dials
        .saturating_mul(2)
        .clamp(1, tokio::sync::Semaphore::MAX_PERMITS);
    type Done = (
        SocketAddr,
        CancellationToken,
        Patience,
        Origin,
        Result<Route, &'static str>,
    );
    let (done_tx, mut done) = mpsc::channel::<Done>(done_capacity);
    // Dial failures by reason, for the debug line.
    let mut fail_why: std::collections::BTreeMap<&'static str, u64> = Default::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_poke: Option<std::time::Instant> = None;
    let (mut dial_ok, mut dial_fail, mut found) = (0u64, 0u64, 0u64);
    // PEX peers may be local only when the user configured a source (CORE-24).
    let local_ok = c.sources.iter().any(|s| s.configured());
    let mut reannounce_open = true;
    let mut reannounce = ReannounceDue::default();
    let mut last_log = std::time::Instant::now();
    loop {
        tokio::select! {
            () = c.cancel.cancelled() => {
                let now = std::time::Instant::now();
                for (&addr, &since) in &live {
                    if now.duration_since(since) >= KNOWN_AFTER {
                        known.note(addr, book.route(addr));
                    }
                }
                // Removed or shutting down: leave the swarm (trackers' `stopped`).
                let leave = futures::future::join_all(c.sources.iter().map(|s| s.stop()));
                let save = save_known(&c, &mut known, true);
                futures::future::join(leave, save).await;
                return;
            }
            changed = c.activity.changed() => {
                if changed.is_err() {
                    return;
                }
                active = c.activity.borrow_and_update().clone();
                let now = std::time::Instant::now();
                for (&addr, &since) in &live {
                    if now.duration_since(since) >= KNOWN_AFTER {
                        known.note(addr, book.route(addr));
                    }
                }
                noted.clear();
                if active.is_none() {
                    // Asleep: a good moment to save, nothing else is going on.
                    save_known(&c, &mut known, true).await;
                    last_save = now;
                }
                for (addr, _) in live.drain() {
                    book.add(addr);
                    book.record_success(addr, now);
                }
                dialing.clear();
                c.counters.dials_in_flight.store(0, Ordering::Relaxed);
                closed_early.clear();
                while closed.try_recv().is_ok() {}
                discovering = active.is_some();
                addrs = if discovering {
                    book.reset_backoff();
                    last_poke = Some(now);
                    tick.reset();
                    discover(c.info_hash, ctx.clone(), &c.sources)
                } else {
                    Box::pin(futures::stream::empty())
                };
            }
            () = c.poke.notified(), if active.is_some() => {
                // Each source limits how often it asks again.
                if !c.private {
                    for s in &c.sources {
                        s.refresh();
                    }
                }
                let now = std::time::Instant::now();
                if last_poke.is_none_or(|t| now.duration_since(t) >= POKE_EVERY) {
                    last_poke = Some(now);
                    tracing::debug!(book = book.len(), "discovery poked: redial all, re-announce");
                    book.reset_backoff();
                    addrs = discover(c.info_hash, ctx.clone(), &c.sources);
                    discovering = true;
                }
            }
            a = addrs.next(), if discovering => match a {
                Some((a, origin)) => {
                    found += 1;
                    c.counters.engine.peers_discovered.fetch_add(1, Ordering::Relaxed);
                    if !blocked(a) {
                        book.add_from(a, origin);
                    }
                }
                None => discovering = false,
            },
            changed = c.reannounce.changed(), if reannounce_open => {
                if changed.is_err() {
                    reannounce_open = false;
                    continue;
                }
                reannounce.changed(tokio::time::Instant::now());
            }
            () = reannounce.wait(), if reannounce.due.is_some() => {
                reannounce.fired(tokio::time::Instant::now());
                for s in &c.sources {
                    s.network_changed();
                }
                if active.is_some() {
                    tracing::debug!("local addresses changed: re-announcing");
                    last_poke = Some(std::time::Instant::now());
                    book.reset_backoff();
                    addrs = discover(c.info_hash, ctx.clone(), &c.sources);
                    discovering = true;
                }
            }
            Some((a, flags)) = c.learned.recv(), if active.is_some() => {
                if let Some(a) = seedpipe_discovery::pex_candidate(a, local_ok) {
                    found += 1;
                    c.counters.engine.peers_discovered.fetch_add(1, Ordering::Relaxed);
                    book.add_from(a, pex_origin(flags));
                    if flags & peer::PEX_SEED != 0 {
                        book.claim_seed(a);
                    }
                }
            }
            Some((addr, phase, patience, origin, res)) = done.recv() => {
                if phase.is_cancelled() {
                    continue;
                }
                dialing.remove(&addr);
                c.counters.dials_in_flight.store(dialing.len(), Ordering::Relaxed);
                let now = std::time::Instant::now();
                let closed_before_done = closed_early.remove(&addr);
                let totals = &c.counters.engine;
                // How it connected, for the next dial to skip what lost; a
                // failed dial forgets it, so a peer that changed is relearned.
                let route = *res.as_ref().unwrap_or(&Route::default());
                book.set_route(addr, route);
                known.set_route(addr, route);
                match res {
                    Ok(_) if !closed_before_done => {
                        // Only a connection that lasts resets the redial backoff.
                        dial_ok += 1;
                        c.counters.dial(DialResult::Ok, origin);
                        if known.contains(addr) {
                            totals.known_peer_dials.inc(0);
                        }
                        live.insert(addr, now);
                    }
                    result => {
                        let why = result.err().unwrap_or(CLOSED_EARLY);
                        *fail_why.entry(why).or_default() += 1;
                        dial_fail += 1;
                        c.counters.dial(dial_result(why), origin);
                        match failure_cap(patience, why, book.failures(addr)) {
                            Some(cap) => book.record_failure_within(addr, now, cap),
                            None => book.record_failure(addr, now),
                        }
                        // Unreachable now: no longer ahead of fresh peers once its
                        // backoff ends (a known peer or one that answered the metadata
                        // lookup), and no longer a hint for the next start.
                        book.forget_good(addr);
                        if known.forget(addr) {
                            totals.known_peer_dials.inc(1);
                        }
                    }
                }
            }
            Some((addr, note)) = closed.recv() => {
                let now = std::time::Instant::now();
                if let Some(since) = live.remove(&addr) {
                    noted.remove(&addr);
                    note_closed(&mut book, &mut known, addr, note, now.duration_since(since), now);
                } else if dialing.contains_key(&addr) {
                    closed_early.insert(addr);
                }
            }
            () = async {
                if let Some(at) = late_at {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if late_at.is_some() => {}
            _ = tick.tick(), if active.is_some() => {
                let now = std::time::Instant::now();
                for (&addr, &since) in &live {
                    if now.duration_since(since) >= KNOWN_AFTER && noted.insert(addr) {
                        known.note(addr, book.route(addr));
                    }
                }
                if now.duration_since(last_save) >= SAVE_KNOWN_EVERY {
                    last_save = now;
                    save_known(&c, &mut known, false).await;
                }
            }
        }
        c.counters.known_peers.store(book.len(), Ordering::Relaxed);
        late_at = None;
        let Some(phase) = active.as_ref().filter(|p| !p.is_cancelled()) else {
            continue;
        };
        // Fill up to the target.
        let peers = c.counters.peers.load(Ordering::Relaxed);
        if last_log.elapsed() >= Duration::from_secs(5) && tracing::enabled!(tracing::Level::DEBUG)
        {
            last_log = std::time::Instant::now();
            tracing::debug!(
                peers,
                book = book.len(),
                candidates = book.candidates(last_log).len(),
                dialing = dialing.len(),
                live = live.len(),
                found,
                dial_ok,
                dial_fail,
                discovering,
                why = ?fail_why,
                "connector"
            );
        }
        // Handed-over peers count before the actor has taken them in.
        let cap = c.counters.peer_cap.load(Ordering::Relaxed);
        // Tokio's clock, as the wake-up for a late dial sleeps on it.
        let now = tokio::time::Instant::now().into_std();
        let started = dialing.values().copied();
        let (slots, late) = dial_room(c.dials, peers.max(live.len()), cap, started, now);
        late_at = late;
        let mut room = cap
            .saturating_sub(peers.max(live.len()) + dialing.len())
            .min(slots);
        if room == 0 && peers.max(live.len()) >= cap {
            // At the cap: a few dials look for replacements of useless or slow
            // peers. Newcomers already past the cap count against them.
            let over = peers.max(live.len()).saturating_sub(cap);
            room = c
                .counters
                .replaceable
                .load(Ordering::Relaxed)
                .min(c.counters.replace_dials.load(Ordering::Relaxed))
                .saturating_sub(dialing.len() + over);
        }
        if room == 0 {
            continue;
        }
        let candidates = book.candidates(std::time::Instant::now());
        let banned: Vec<SocketAddr> = {
            let bans = c
                .banned
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            candidates
                .iter()
                .copied()
                .filter(|&addr| bans.refuses(addr, true))
                .collect()
        };
        let waiting = dial_waiting(&book, &live, &dialing, banned.len());
        let slots = room;
        for addr in candidates {
            if room == 0 {
                break;
            }
            if banned.contains(&addr) {
                book.ban(addr);
                known.forget(addr);
                continue;
            }
            if live.contains_key(&addr) || dialing.contains_key(&addr) {
                continue;
            }
            room -= 1;
            dialing.insert(addr, now);
            c.counters
                .dials_in_flight
                .store(dialing.len(), Ordering::Relaxed);
            let fresh = book.untried(addr) && !known.contains(addr);
            let patience = dial_patience(waiting, slots, fresh);
            let origin = book.origin(addr);
            let route = book.route(addr);
            let dialer = c.dialer.clone();
            let engine_totals = c.counters.engine.clone();
            let tx = c.tx.clone();
            let phase = phase.clone();
            let done_tx = done_tx.clone();
            tokio::spawn(async move {
                let connect = async {
                    let step = |step| {
                        if step == DialStep::Encrypted {
                            engine_totals.encrypted_peers.inc(crate::metrics::OUTBOUND);
                        }
                    };
                    let (conn, route) = dialer
                        .open_peer_via(addr, &local, patience, route, &step)
                        .await
                        .map_err(|e| dial_error(&e, patience))?;
                    tx.send(ActorMsg::NewPeer {
                        conn,
                        addr,
                        activity: Some(phase.clone()),
                    })
                    .await
                    .map_err(|_| "actor gone")?;
                    Ok(route)
                };
                let res = tokio::select! {
                    () = phase.cancelled() => return,
                    res = connect => res,
                };
                let _ = done_tx.send((addr, phase, patience, origin, res)).await;
            });
        }
        let started = dialing.values().copied();
        late_at = dial_room(c.dials, peers.max(live.len()), cap, started, now).1;
    }
}

/// Where a peer PEX named came from: a peer that connected to it (the BEP 11
/// reachable flag), or just a peer that heard of it.
fn pex_origin(flags: u8) -> Origin {
    if flags & peer::PEX_REACHABLE != 0 {
        Origin::PexReachable
    } else {
        Origin::Pex
    }
}

/// Why a dial counts as failed although it connected: the torrent closed the
/// connection (full, asleep, shutting down) before the dial reported done.
const CLOSED_EARLY: &str = "closed early";

/// The failure reason [`connect`] logs and counts for a dial.
fn dial_error(error: &DialError, patience: Patience) -> &'static str {
    use std::io::ErrorKind;
    match error {
        DialError::Connect(e) => match e.kind() {
            ErrorKind::TimedOut if patience == Patience::Probe => "probe timeout",
            ErrorKind::TimedOut => "connect timeout",
            ErrorKind::ConnectionRefused => "refused",
            ErrorKind::ConnectionReset => "reset",
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => "unreachable",
            _ => "connect other",
        },
        DialError::Handshake(e) => match e {
            WireError::HandshakeTimeout => "handshake timeout",
            WireError::InfoHashMismatch => "info hash",
            WireError::SelfConnection => "self",
            WireError::Io(e) if e.kind() == ErrorKind::UnexpectedEof => "handshake eof",
            WireError::Io(_) => "handshake io",
            _ => "handshake other",
        },
    }
}

/// The metric outcome of a dial failure reason from [`connect`].
fn dial_result(why: &str) -> DialResult {
    match why {
        "connect timeout" | "probe timeout" => DialResult::Timeout,
        "refused" => DialResult::Refused,
        "reset" => DialResult::Reset,
        "unreachable" => DialResult::Unreachable,
        CLOSED_EARLY => DialResult::ClosedEarly,
        why if why.starts_with("handshake") || why == "info hash" || why == "self" => {
            DialResult::HandshakeFailed
        }
        _ => DialResult::Other,
    }
}

/// Inbound connections allowed to be mid-handshake at once.
const INBOUND_HANDSHAKES: usize = 64;
/// How long an inbound connection may take from accept to a finished handshake,
/// MSE exchange included, so a slow peer holds a handshake slot no longer with
/// encryption on than without.
const INBOUND_SETUP_TIMEOUT: Duration = Duration::from_secs(8);

/// Our handshake capabilities.
const CAPS: Capabilities = Capabilities {
    extended: true,
    fast: true,
    dht: false,
};

/// Accept inbound peers and hand each to the torrent its handshake names.
async fn accept_loop(
    mut sup: SocketSupervisor,
    torrents: Arc<RwLock<HashMap<Id20, TorrentHandle>>>,
    peer_id: Id20,
    metrics: Arc<EngineMetrics>,
    blocklist: Option<Arc<blocklist::PeerBlocklist>>,
    dialer: Arc<Dialer>,
    cancel: CancellationToken,
) {
    let encryption = dialer.encryption();
    // Pending inbound handshakes (each holds a socket for up to INBOUND_SETUP_TIMEOUT).
    let pending = Arc::new(Semaphore::new(INBOUND_HANDSHAKES));
    loop {
        let inbound = tokio::select! {
            () = cancel.cancelled() => return,
            c = sup.accept() => match c {
                Some(c) => c,
                None => return,
            },
        };
        let utp = inbound.kind == TransportKind::Utp;
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            tracing::debug!(addr = %inbound.remote, "too many pending inbound handshakes");
            metrics.inbound(utp, crate::metrics::INBOUND_REJECTED);
            continue;
        };
        let torrents = torrents.clone();
        let metrics = metrics.clone();
        let cancel = cancel.clone();
        let blocklist = blocklist.clone();
        let dialer = dialer.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Some(list) = &blocklist {
                list.load().await;
                if list.blocks(inbound.remote.ip(), crate::metrics::INBOUND) {
                    tracing::debug!(addr = %inbound.remote, "inbound peer on the IP blocklist");
                    metrics.inbound(utp, crate::metrics::INBOUND_REJECTED);
                    return;
                }
            }
            let mut found: Option<TorrentHandle> = None;
            // The handshake named an info hash (so a failure after it is a refusal).
            let mut looked_up = false;
            let mut encrypted = false;
            let accept = async {
                let served = || {
                    let torrents = torrents
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    torrents.keys().copied().collect()
                };
                let io = dialer.wrap_inbound(inbound.kind, inbound.io).await?;
                let (io, named) = seedpipe_wire::accept_encrypted(io, encryption, served).await?;
                encrypted = named.is_some();
                PeerConnection::accept(io, |ih| {
                    looked_up = true;
                    let t = torrents
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&ih)
                        .cloned()
                        // An encrypted peer's handshake must name the torrent its
                        // exchange was keyed with.
                        .filter(|_| named.is_none_or(|named| named == ih))
                        .filter(|t| {
                            let banned = t
                                .inner
                                .banned
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .refuses(inbound.remote, false);
                            !banned
                                && !t.inner.counters.asleep.load(Ordering::Acquire)
                                && t.inner.counters.peers.load(Ordering::Relaxed)
                                    < t.inner.counters.peer_cap.load(Ordering::Relaxed)
                                        + t.inner.counters.replaceable.load(Ordering::Relaxed).min(
                                            t.inner.counters.replace_dials.load(Ordering::Relaxed),
                                        )
                        });
                    let local = t.as_ref().map(|_| Handshake::new(ih, peer_id, CAPS));
                    found = t;
                    local
                })
                .await
            };
            let accept = async {
                tokio::time::timeout(INBOUND_SETUP_TIMEOUT, accept)
                    .await
                    .unwrap_or(Err(seedpipe_wire::WireError::HandshakeTimeout))
            };
            let conn = tokio::select! {
                () = cancel.cancelled() => return,
                c = accept => c,
            };
            // Refused: no torrent took the info hash (unknown, asleep, full, banned
            // peer) or it is being removed.
            let result = match (&conn, &found) {
                (Ok(_), Some(t)) if !t.inner.closing.load(Ordering::Acquire) => {
                    crate::metrics::INBOUND_ACCEPTED
                }
                (Err(_), None) if looked_up => crate::metrics::INBOUND_REJECTED,
                (Err(_), _) => crate::metrics::INBOUND_HANDSHAKE_FAILED,
                _ => crate::metrics::INBOUND_REJECTED,
            };
            metrics.inbound(utp, result);
            if encrypted {
                metrics.encrypted_peers.inc(crate::metrics::INBOUND);
            }
            match (conn, found) {
                (Ok(conn), Some(t)) if !t.inner.closing.load(Ordering::Acquire) => {
                    let _ = t
                        .inner
                        .ctl
                        .send(ActorMsg::NewPeer {
                            conn,
                            addr: inbound.remote,
                            activity: None,
                        })
                        .await;
                }
                (Err(e), _) => {
                    tracing::debug!(addr = %inbound.remote, error = %e, "inbound handshake failed");
                }
                _ => {}
            }
        });
    }
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Remember how an outbound connection to `addr` that lasted `lasted` ended.
/// A peer that stayed a while starts its redial backoff afresh; one that drops
/// soon after the handshake keeps doubling it. One dropped as slow waits
/// [`SLOW_BACKOFF`] and is no longer a known peer; a seeder or a fast peer is
/// dialled first next time, here and (as a known peer) after a restart.
fn note_closed(
    book: &mut PeerBook,
    known: &mut known_peers::KnownPeers,
    addr: SocketAddr,
    note: actor::CloseNote,
    lasted: Duration,
    now: std::time::Instant,
) {
    // The book may have evicted it while it was connected.
    book.add(addr);
    if note == actor::CloseNote::Slow {
        book.demote(addr, SLOW_BACKOFF, now);
        known.forget(addr);
        return;
    }
    if lasted >= GOOD_CONNECTION {
        book.record_success(addr, now);
    }
    book.record_failure(addr, now);
    if let actor::CloseNote::Good { seed, fast } = note {
        book.hint(addr, seed, fast);
        known.note(addr, book.route(addr));
    }
}

/// Keep newly made tracker clients in `slot`; when making them failed, the
/// ones already there (HTTP-capable, if without UDP) rather than none, so a
/// failed rebuild never costs a torrent its trackers.
fn settle_tracker_clients(
    slot: &mut Option<TrackerClients>,
    made: std::io::Result<TrackerClients>,
) -> Option<TrackerClients> {
    match made {
        Ok(clients) => Some(slot.insert(clients).clone()),
        Err(error) => {
            if slot.is_some() {
                tracing::warn!(%error, "tracker client rebuild failed; keeping the old clients");
            } else {
                tracing::warn!(%error, "tracker client failed");
            }
            slot.clone()
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod private_tests {
    use super::*;

    #[test]
    fn dials_wait_long_only_when_nothing_else_waits_for_the_slot() {
        // A backlog: a fresh address is probed, a known one dialled in full.
        assert_eq!(dial_patience(5, 4, true), Patience::Probe);
        assert_eq!(dial_patience(5, 4, false), Patience::Full);
        // As many addresses as slots, or fewer: every dial waits long.
        assert_eq!(dial_patience(4, 4, true), Patience::Long);
        assert_eq!(dial_patience(1, 4, false), Patience::Long);
    }

    /// A book with many addresses backing off is no small swarm, though only
    /// a few are due at a time: they are dialled with the usual patience.
    #[test]
    fn addresses_backing_off_still_count_as_waiting() {
        let now = std::time::Instant::now();
        let a = |i: u8| SocketAddr::from(([10, 0, 0, i], 6881));
        let mut book = PeerBook::new(BOOK_CAPACITY);
        for i in 1..=40 {
            book.add(a(i));
        }
        for i in 1..=37 {
            book.record_failure(a(i), now);
        }
        assert_eq!(book.candidates(now).len(), 3);
        let live = HashMap::from([(a(38), now), (a(99), now)]);
        let dialing = HashMap::from([(a(39), now)]);
        assert_eq!(dial_waiting(&book, &live, &dialing, 1), 37);
        assert_eq!(dial_patience(37, 32, true), Patience::Probe);
    }

    /// A timed-out long dial backs off at most 4 s only for its first few
    /// failures; a dead address then backs off in full.
    #[test]
    fn the_scarce_backoff_ends_after_a_few_tries() {
        let timeout = "connect timeout";
        assert_eq!(
            failure_cap(Patience::Long, timeout, 0),
            Some(SCARCE_BACKOFF)
        );
        assert_eq!(
            failure_cap(Patience::Long, timeout, SCARCE_TRIES - 1),
            Some(SCARCE_BACKOFF)
        );
        assert_eq!(failure_cap(Patience::Long, timeout, SCARCE_TRIES), None);
        assert_eq!(failure_cap(Patience::Full, timeout, 0), None);
        assert_eq!(failure_cap(Patience::Long, "connect refused", 0), None);
    }

    #[test]
    fn late_dials_leave_their_slots_only_while_peers_are_few() {
        let now = std::time::Instant::now() + Duration::from_secs(10);
        let ago = |ms: u64| now - Duration::from_millis(ms);
        let room = |limit, peers, started: &[u64]| {
            let (room, next) = dial_room(limit, peers, 0, started.iter().map(|&ms| ago(ms)), now);
            (room, next.map(|at| at.duration_since(now).as_millis()))
        };
        assert_eq!(room(4, 0, &[]), (4, None));
        // Fresh dials hold their slots; the oldest of them turns late first.
        assert_eq!(room(4, 0, &[100, 499, 0, 300]), (0, Some(1)));
        // A dial exactly 500 ms old is late.
        assert_eq!(room(4, 1, &[500, 900, 100, 200]), (2, Some(300)));
        // Twice the limit in all, and then no wake-up.
        assert_eq!(room(4, 0, &[900, 900, 900, 900, 900, 900]), (2, None));
        assert_eq!(
            room(4, 0, &[900, 900, 900, 900, 900, 900, 100]),
            (1, Some(400))
        );
        assert_eq!(
            room(4, 0, &[900, 900, 900, 900, 100, 100, 100, 100]),
            (0, None)
        );
        // With half the limit in peers, every dial counts.
        assert_eq!(room(4, 2, &[900, 900, 900]), (1, None));
        assert_eq!(room(4, 2, &[900, 900, 900, 900, 900]), (0, None));
        // Not while it has under half the peers it wants: a TV at 16 dials
        // and 40 peers keeps passing late dials until it has 20.
        let wants = |limit, peers, cap, started: &[u64]| {
            dial_room(limit, peers, cap, started.iter().map(|&ms| ago(ms)), now).0
        };
        assert_eq!(wants(4, 2, 10, &[900, 900, 900]), 4);
        assert_eq!(wants(4, 4, 10, &[900, 900, 900, 100]), 3);
        assert_eq!(wants(4, 5, 10, &[900, 900, 900]), 1);
        assert_eq!(room(0, 0, &[]), (0, None));
        assert_eq!(room(1, 0, &[900]), (1, None));
        assert_eq!(
            room(usize::MAX, 0, &[900, 100]),
            (usize::MAX - 2, Some(400))
        );
    }

    /// A magnet's file selection (`so`) is never expanded: these ranges would
    /// abort the process or panic. Its info hash and trackers are still read.
    #[test]
    fn magnet_file_selections_are_ignored() {
        let hash = "cfe1119f0123456789abcdef0123456789abcdef";
        for so in [
            "so=0,2-4",
            "so=0-11111111111110000",
            "so=0-18446744073709551615",
            "s%6f=0-18446744073709551615",
        ] {
            let uri = format!("magnet:?xt=urn:btih:{hash}&{so}&tr=udp%3A%2F%2Ft.example%3A6969");
            let Ok(Link::Magnet {
                info_hash,
                trackers,
            }) = Link::parse(&uri)
            else {
                panic!("{uri} is a magnet link");
            };
            assert_eq!(info_hash.as_string(), hash);
            assert_eq!(trackers, ["udp://t.example:6969"]);
        }
    }

    /// The peer ID names seedpipe and its version, Azureus style.
    #[test]
    fn peer_id_prefix_encodes_the_version() {
        let version = seedpipe_types::build::VERSION;
        let mut parts = version.split(['.', '-', '+']);
        let mut digit = || {
            let part: u32 = parts.next().unwrap().parse().unwrap();
            char::from_digit(part.min(35), 36)
                .unwrap()
                .to_ascii_uppercase()
        };
        let expected = format!("-SE{}{}{}0-", digit(), digit(), digit());
        assert_eq!(std::str::from_utf8(&PEER_ID_PREFIX).unwrap(), expected);
        let id = EngineConfig::default().peer_id.0;
        assert_eq!(id[..8], PEER_ID_PREFIX);
        assert!(id[8..].iter().all(u8::is_ascii_digit));
    }

    /// A PEX peer that the sender connected to (BEP 11 flag 0x10) is dialled
    /// ahead of one it only heard of; the seed flag alone does not do that.
    #[test]
    fn the_pex_reachable_flag_picks_the_origin() {
        assert_eq!(pex_origin(0x10), Origin::PexReachable);
        assert_eq!(pex_origin(0x12), Origin::PexReachable);
        assert_eq!(pex_origin(0x02), Origin::Pex);
        assert_eq!(pex_origin(0), Origin::Pex);
    }

    /// How a connection ended orders the next dials: a fast peer's close puts
    /// it first in the book and at the front of the known peers (saved in the
    /// same format), a slow drop holds it back for `SLOW_BACKOFF` and forgets
    /// it, a plain close only backs off.
    #[test]
    fn closes_order_the_book_and_known_peers_by_quality() {
        let a = |last: u8| SocketAddr::from(([198, 51, 100, last], 6881));
        let now = std::time::Instant::now();
        let mut book = PeerBook::new(16);
        let mut known = known_peers::KnownPeers::default();
        for i in 1..=4 {
            book.add(a(i));
            known.note(a(i), Route::default());
        }
        let long = GOOD_CONNECTION;
        note_closed(
            &mut book,
            &mut known,
            a(1),
            actor::CloseNote::Good {
                seed: false,
                fast: true,
            },
            long,
            now,
        );
        note_closed(
            &mut book,
            &mut known,
            a(2),
            actor::CloseNote::Slow,
            long,
            now,
        );
        note_closed(
            &mut book,
            &mut known,
            a(3),
            actor::CloseNote::Plain,
            long,
            now,
        );
        let first: Vec<SocketAddr> = known.iter().collect();
        assert_eq!(first, [a(1), a(4), a(3)]);
        let later = now + Duration::from_secs(5);
        let order = book.candidates(later);
        assert_eq!(order[0], a(1));
        assert!(!order.contains(&a(2)), "held back");
        assert!(book.candidates(now + SLOW_BACKOFF).contains(&a(2)));
        let saved = known.encode();
        assert_eq!(
            known_peers::KnownPeers::decode(&saved)
                .iter()
                .collect::<Vec<_>>(),
            first
        );
    }

    /// A failed rebuild of the shared tracker clients keeps the cached ones
    /// instead of leaving a torrent with no trackers; with nothing cached it
    /// still fails, and a successful one replaces them.
    #[tokio::test]
    async fn a_failed_tracker_client_rebuild_keeps_the_old_clients() {
        let failed = || Err(std::io::Error::other("interface went away"));
        let mut slot = None;
        assert!(settle_tracker_clients(&mut slot, failed()).is_none());
        let old = TrackerClients::new().await.unwrap();
        let mut slot = Some(old.clone());
        let kept = settle_tracker_clients(&mut slot, failed());
        assert!(kept.is_some() && slot.is_some());
        assert_eq!(old.users(), 3, "the cached clients are kept and handed out");
        let new = TrackerClients::new().await.unwrap();
        let got = settle_tracker_clients(&mut slot, Ok(new.clone()));
        assert!(got.is_some());
        assert_eq!(
            (old.users(), new.users()),
            (2, 3),
            "the new clients replace them"
        );
    }

    /// CORE-16: an actor takes the payload cap from the pool, not from a message a
    /// full inbox could drop, so any turn after a change applies it.
    #[tokio::test]
    async fn actors_take_the_cap_from_the_pool() {
        let eng = Engine::start(EngineConfig {
            dht: false,
            listen: None,
            upnp: false,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        let mut info = b"d6:lengthi65536e4:name1:a12:piece lengthi65536e6:pieces20:".to_vec();
        info.extend_from_slice(&[0; 20]);
        info.push(b'e');
        let mut h = <librqbit_sha1_wrapper::Sha1 as librqbit_sha1_wrapper::ISha1>::new();
        librqbit_sha1_wrapper::ISha1::update(&mut h, &info);
        let ih = Id20::new(librqbit_sha1_wrapper::ISha1::finish(h));
        let meta = Meta::from_info(ih, &info, vec![]).unwrap();
        let t = eng.add(meta, AddOptions::default()).unwrap();
        // As a lost CapChanged left it: the pool moved, the actor only woke.
        eng.inner.pool.set_cap(3 << 30);
        t.inner.ctl.send(ActorMsg::Wake).await.unwrap();
        let report = t.debug_report().await.unwrap();
        assert!(report.contains(" cap=3072MiB"), "{report}");
        eng.shutdown().await;
    }

    /// The cache burst's limit follows the allowance the platform sets, within
    /// the configured burst; the TV profile starts with none.
    #[tokio::test]
    async fn burst_allowance_sets_the_limit() {
        let eng = Engine::start(EngineConfig {
            dht: false,
            listen: None,
            upnp: false,
            hash_threads: Some(1),
            ..EngineConfig::tv()
        })
        .await;
        assert_eq!(
            EngineConfig::default().burst_allowance,
            0,
            "no burst until the host's memory is measured"
        );
        let status = eng.burst_status();
        assert_eq!(
            (status.state, status.base, status.limit, status.max),
            (BurstState::Off, 32 << 20, 32 << 20, 128 << 20)
        );
        eng.set_burst_allowance(64 << 20);
        let status = eng.burst_status();
        assert_eq!((status.state, status.limit), (BurstState::Idle, 96 << 20));
        eng.set_burst_allowance(u64::MAX);
        assert_eq!(eng.burst_status().limit, 128 << 20, "the configured burst");
        // Nothing is cached, so nothing grows; memory pressure turns it off.
        assert_eq!(eng.pool().cap_bytes(), 32 << 20);
        eng.set_burst_allowance(0);
        assert_eq!(eng.burst_status().state, BurstState::Off);
        eng.shutdown().await;
    }

    /// A burst of network changes re-announces once, after it settles; rounds
    /// stay `POKE_EVERY` apart, and a change inside the window still gets one.
    #[test]
    fn network_changes_reannounce_at_most_every_thirty_seconds() {
        let t0 = tokio::time::Instant::now();
        let mut due = ReannounceDue::default();
        due.changed(t0);
        due.changed(t0 + Duration::from_millis(300));
        assert_eq!(due.due, Some(t0 + REANNOUNCE_SETTLE));
        due.fired(t0 + REANNOUNCE_SETTLE);
        assert_eq!(due.due, None);
        due.changed(t0 + Duration::from_secs(5));
        due.changed(t0 + Duration::from_secs(10));
        assert_eq!(due.due, Some(t0 + REANNOUNCE_SETTLE + POKE_EVERY));
        due.fired(t0 + REANNOUNCE_SETTLE + POKE_EVERY);
        let later = t0 + Duration::from_secs(120);
        due.changed(later);
        assert_eq!(due.due, Some(later + REANNOUNCE_SETTLE));
    }

    /// BEP 27: a private torrent's peers come from its trackers only.
    #[tokio::test]
    async fn private_torrents_never_use_the_dht() {
        let eng = Engine::start(EngineConfig {
            dht: true,
            listen: None,
            upnp: false,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        let sources = eng.sources(&[], &AddOptions::default(), true).await;
        assert!(sources.is_empty());
        assert!(
            eng.inner.trackers.lock().await.is_none(),
            "no trackers, no client"
        );
        assert!(
            lock(&eng.inner.dht).is_none(),
            "the DHT was not even started"
        );
        assert!(eng.config().public_trackers, "on, yet not asked");
    }

    /// With the DHT off a torrent without trackers gets no public ones either.
    #[tokio::test]
    async fn public_trackers_follow_the_dht() {
        let eng = Engine::start(EngineConfig {
            dht: false,
            lsd: false,
            listen: None,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        let sources = eng.sources(&[], &AddOptions::default(), false).await;
        assert!(sources.is_empty());
    }

    /// BEP 27 again, for LSD: a reachable listener with LSD on still gives a
    /// private torrent no LAN discovery, and nothing starts port mapping.
    #[tokio::test]
    async fn private_torrents_never_use_lsd() {
        let eng = Engine::start(EngineConfig {
            dht: false,
            lsd: true,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        assert!(eng.reachable());
        let sources = eng.sources(&[], &AddOptions::default(), true).await;
        assert!(sources.is_empty());
        assert!(lock(&eng.inner.lsd).is_none(), "LSD was not even started");
        assert!(!eng.inner.mapping.load(Ordering::Acquire));
        eng.shutdown().await;
    }

    /// Port mapping waits for a torrent that looks for swarm peers, and never
    /// starts for a listener other hosts cannot reach.
    #[tokio::test]
    async fn port_mapping_starts_lazily_and_only_when_reachable() {
        let wildcard = Engine::start(EngineConfig {
            dht: false,
            lsd: false,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        assert!(wildcard.config().upnp && wildcard.config().natpmp);
        assert!(
            !wildcard.inner.mapping.load(Ordering::Acquire),
            "idle: nothing sent"
        );
        let manual = AddOptions {
            peers: vec![SocketAddr::from(([127, 0, 0, 1], 9))],
            ..AddOptions::default()
        };
        wildcard.sources(&[], &manual, false).await;
        assert!(
            !wildcard.inner.mapping.load(Ordering::Acquire),
            "configured peers alone need no mapping"
        );
        wildcard.shutdown().await;

        let loopback = Engine::start(EngineConfig {
            dht: false,
            lsd: true,
            listen: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        assert!(!loopback.reachable());
        let trackers = ["udp://127.0.0.1:9/announce".to_owned()];
        let sources = loopback
            .sources(&trackers, &AddOptions::default(), false)
            .await;
        assert_eq!(sources.len(), 1, "the tracker; no LSD on loopback");
        assert!(!loopback.inner.mapping.load(Ordering::Acquire));
        loopback.shutdown().await;
    }

    /// CORE-13: every torrent announces through one HTTP client and UDP socket.
    #[tokio::test]
    async fn torrents_share_one_tracker_client() {
        let eng = Engine::start(EngineConfig {
            dht: false,
            listen: None,
            upnp: false,
            hash_threads: Some(1),
            ..EngineConfig::default()
        })
        .await;
        let trackers = ["udp://127.0.0.1:1/announce".to_owned()];
        let a = eng.sources(&trackers, &AddOptions::default(), false).await;
        let b = eng.sources(&trackers, &AddOptions::default(), true).await;
        assert_eq!((a.len(), b.len()), (1, 1));
        let clients = eng.inner.trackers.lock().await.clone().unwrap();
        // The engine, the two sources and this clone.
        assert_eq!(clients.users(), 4);
        drop((a, b));
        assert_eq!(clients.users(), 2);
        eng.shutdown().await;
        assert_eq!(clients.users(), 1, "shutdown lets go of them");
    }
}
