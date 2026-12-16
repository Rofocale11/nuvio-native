use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque, hash_map::RandomState},
    hash::BuildHasher,
    net::SocketAddr,
    time::{Duration, Instant},
};

use seedpipe_wire::Route;

use crate::valid_peer;

/// `Peer::hint` bits: confirmed by a connection (`SEED`, `FAST`), or only
/// claimed by another peer (`CLAIMED`, the PEX seed flag).
const SEED: u8 = 1;
const FAST: u8 = 2;
const CLAIMED: u8 = 4;

/// The longest redial backoff: 1 s doubling up to this.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Where an address came from. Untried addresses are dialled by how likely
/// their source is to name a peer that answers ([`PeerBook::candidates`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Origin {
    /// A source that does not say (manual peers, tests).
    #[default]
    Other,
    Tracker,
    /// Local service discovery: a peer on the LAN.
    Lsd,
    /// PEX with the BEP 11 reachable flag: the sender connected to it.
    PexReachable,
    Pex,
    Dht,
    /// Heard of, answered or failed during the metadata lookup.
    Lookup,
    /// Held a connection in an earlier session.
    Known,
}

impl Origin {
    /// Every origin, in `as usize` order.
    pub const ALL: [Origin; 8] = [
        Origin::Other,
        Origin::Tracker,
        Origin::Lsd,
        Origin::PexReachable,
        Origin::Pex,
        Origin::Dht,
        Origin::Lookup,
        Origin::Known,
    ];

    /// The name stats use.
    pub fn name(self) -> &'static str {
        match self {
            Origin::Other => "other",
            Origin::Tracker => "tracker",
            Origin::Lsd => "lsd",
            Origin::PexReachable => "pex_reachable",
            Origin::Pex => "pex",
            Origin::Dht => "dht",
            Origin::Lookup => "lookup",
            Origin::Known => "known",
        }
    }

    /// Dial class, most likely to answer first: a tracker, the LAN or a
    /// configured peer; PEX from a peer that connected to it; other PEX and
    /// the lookup's leftovers; DHT values, the stalest.
    pub(crate) fn class(self) -> usize {
        match self {
            Origin::Other | Origin::Tracker | Origin::Lsd | Origin::Known => 0,
            Origin::PexReachable => 1,
            Origin::Pex | Origin::Lookup => 2,
            Origin::Dht => 3,
        }
    }
}

/// How far apart [`PeerBook::candidates`] puts the addresses of each dial
/// class among otherwise equal ones: 12 / weight for weights 4, 3, 2, 1. With
/// all classes plentiful, of every 10 dials 4 go to class 0 and 1 to the DHT,
/// so a DHT-only swarm is not starved.
const CLASS_STRIDE: [u32; 4] = [3, 4, 6, 12];

#[derive(Default)]
struct Peer {
    failures: u32,
    retry_at: Option<Instant>,
    last_good: Option<Instant>,
    /// What its last connection showed ([`PeerBook::hint`]): `SEED`, `FAST`;
    /// or what another peer claimed ([`PeerBook::claim_seed`]): `CLAIMED`.
    hint: u8,
    /// Dropped as slow ([`PeerBook::demote`]): behind every other peer.
    demoted: bool,
    /// The most promising source that named it.
    origin: Origin,
    /// How its last connection was made ([`PeerBook::set_route`]), as
    /// [`Route::to_bits`]: one byte, in the struct's padding.
    route: u8,
}

/// Bounded set of candidate peers with backoff. When full, a new address replaces the
/// least useful entry that has failed (or was demoted); healthy and never-tried
/// entries are kept. Peers that were fast or seeders are dialled first.
pub struct PeerBook {
    capacity: usize,
    peers: HashMap<SocketAddr, Peer>,
    banned: HashSet<SocketAddr>,
    ban_order: VecDeque<SocketAddr>,
    /// Random per book: the last tiebreak of `candidates`, so equal peers are
    /// not dialled in address order (always the same low IPs first).
    salt: RandomState,
}

impl PeerBook {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            peers: HashMap::new(),
            banned: HashSet::new(),
            ban_order: VecDeque::new(),
            salt: RandomState::new(),
        }
    }

    /// Add an address of unknown origin ([`Origin::Other`]); one already in
    /// the book keeps its origin.
    pub fn add(&mut self, addr: SocketAddr) -> bool {
        self.insert(addr, Origin::Other)
    }

    /// Add an address `origin` named. One already in the book moves to the
    /// more promising of its two origins.
    pub fn add_from(&mut self, addr: SocketAddr, origin: Origin) -> bool {
        if let Some(peer) = self.peers.get_mut(&normalize(addr)) {
            if origin.class() < peer.origin.class() {
                peer.origin = origin;
            }
            return false;
        }
        self.insert(addr, origin)
    }

    /// Where the address came from ([`Origin::Other`] if not in the book).
    pub fn origin(&self, addr: SocketAddr) -> Origin {
        self.peers
            .get(&normalize(addr))
            .map_or(Origin::Other, |peer| peer.origin)
    }

    fn insert(&mut self, addr: SocketAddr, origin: Origin) -> bool {
        let addr = normalize(addr);
        if self.capacity == 0
            || !valid_peer(addr)
            || self.banned.contains(&addr)
            || self.peers.contains_key(&addr)
        {
            return false;
        }
        if self.peers.len() >= self.capacity {
            // Prefer evicting demoted peers, then never-good peers without a
            // hint with the most failures, then the stalest.
            let victim = self
                .peers
                .iter()
                .filter(|(_, peer)| peer.demoted || peer.failures > 0)
                .min_by_key(|(addr, peer)| {
                    (
                        !peer.demoted,
                        peer.hint & (SEED | FAST) != 0,
                        peer.last_good.is_some(),
                        std::cmp::Reverse(peer.failures),
                        peer.last_good,
                        **addr,
                    )
                })
                .map(|(addr, _)| *addr);
            let Some(victim) = victim else {
                return false;
            };
            self.peers.remove(&victim);
        }
        self.peers.insert(
            addr,
            Peer {
                origin,
                ..Peer::default()
            },
        );
        true
    }

    /// The peer failed or closed: back off, and drop an unconfirmed seed
    /// claim (only a connection keeps a hint).
    pub fn record_failure(&mut self, addr: SocketAddr, now: Instant) {
        self.record_failure_within(addr, now, MAX_BACKOFF);
    }

    /// [`record_failure`](Self::record_failure), backing off at most `cap`:
    /// for a dial that timed out while nothing else waited for its slot.
    pub fn record_failure_within(&mut self, addr: SocketAddr, now: Instant, cap: Duration) {
        let addr = normalize(addr);
        if let Some(peer) = self.peers.get_mut(&addr) {
            let backoff = Duration::from_secs(1 << peer.failures.min(6));
            peer.retry_at = Some(now + backoff.min(MAX_BACKOFF).min(cap));
            peer.failures = peer.failures.saturating_add(1);
            peer.hint &= !CLAIMED;
        }
    }

    pub fn record_success(&mut self, addr: SocketAddr, now: Instant) {
        let addr = normalize(addr);
        if let Some(peer) = self.peers.get_mut(&addr) {
            peer.failures = 0;
            peer.retry_at = None;
            peer.last_good = Some(now);
        }
    }

    /// What a connection to the peer showed: it holds every piece (`seed`), or
    /// it was among the fastest (`fast`). Hinted peers are dialled first. Adds
    /// to earlier hints and lifts a demotion.
    pub fn hint(&mut self, addr: SocketAddr, seed: bool, fast: bool) {
        if let Some(peer) = self.peers.get_mut(&normalize(addr)) {
            peer.hint |= if seed { SEED } else { 0 } | if fast { FAST } else { 0 };
            peer.demoted &= !(seed || fast);
        }
    }

    /// Another peer says this one is a seeder (the PEX seed flag). Unverified,
    /// so it only orders the peer ahead of other untried ones, lifts no
    /// demotion, and is gone after a failed dial.
    pub fn claim_seed(&mut self, addr: SocketAddr) {
        if let Some(peer) = self.peers.get_mut(&normalize(addr))
            && !peer.demoted
        {
            peer.hint |= CLAIMED;
        }
    }

    /// The peer was dropped as too slow: not dialled again for `wait`, and then
    /// behind every peer that was not; its hints are gone.
    pub fn demote(&mut self, addr: SocketAddr, wait: Duration, now: Instant) {
        if let Some(peer) = self.peers.get_mut(&normalize(addr)) {
            peer.retry_at = Some(now + wait);
            peer.demoted = true;
            peer.hint = 0;
        }
    }

    /// How the peer's last connection was made: the next dial skips what lost.
    /// [`Route::default`] for an address not in the book.
    pub fn route(&self, addr: SocketAddr) -> Route {
        self.peers
            .get(&normalize(addr))
            .map_or(Route::default(), |peer| Route::from_bits(peer.route))
    }

    /// Remember how a dial to the peer connected, or forget it with
    /// [`Route::default`] after a dial that failed (a changed peer is
    /// learned again).
    pub fn set_route(&mut self, addr: SocketAddr, route: Route) {
        if let Some(peer) = self.peers.get_mut(&normalize(addr)) {
            peer.route = route.to_bits();
        }
    }

    /// Drop the peer's good standing and hints (it ranks with untried peers
    /// again) but keep its backoff: it did not answer a dial.
    pub fn forget_good(&mut self, addr: SocketAddr) {
        if let Some(peer) = self.peers.get_mut(&normalize(addr)) {
            peer.last_good = None;
            peer.hint = 0;
        }
    }

    /// Remove the peer and refuse it later. Bans are bounded by the same capacity, and
    /// only the oldest ban is forgotten when that bound is reached.
    pub fn ban(&mut self, addr: SocketAddr) {
        let addr = normalize(addr);
        self.peers.remove(&addr);
        if !self.banned.insert(addr) {
            return;
        }
        self.ban_order.push_back(addr);
        while self.ban_order.len() > self.capacity.max(1) {
            if let Some(oldest) = self.ban_order.pop_front() {
                self.banned.remove(&oldest);
            }
        }
    }

    /// Make every known peer dialable now (a stream is starving: try them all).
    pub fn reset_backoff(&mut self) {
        for peer in self.peers.values_mut() {
            peer.retry_at = None;
        }
    }

    /// Whether `addr` is in the book.
    pub fn contains(&self, addr: SocketAddr) -> bool {
        self.peers.contains_key(&normalize(addr))
    }

    /// How many times in a row `addr` failed (0 if not in the book).
    pub fn failures(&self, addr: SocketAddr) -> u32 {
        self.peers
            .get(&normalize(addr))
            .map_or(0, |peer| peer.failures)
    }

    /// Whether `addr` is in the book and has neither answered nor failed yet.
    pub fn untried(&self, addr: SocketAddr) -> bool {
        self.peers
            .get(&normalize(addr))
            .is_some_and(|peer| peer.failures == 0 && peer.last_good.is_none())
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// Peers to dial now, best first: fast, then seeders (hints a connection
    /// confirmed), then not demoted; then live before untried before failed,
    /// so a peer that missed a short first try waits behind fresh addresses;
    /// then claimed seeders. Equal peers go by dial class ([`Origin`]),
    /// interleaved by [`CLASS_STRIDE`] rather than one class after another;
    /// then in a random order of this book.
    pub fn candidates(&self, now: Instant) -> Vec<SocketAddr> {
        let mut peers: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, peer)| peer.retry_at.is_none_or(|retry| retry <= now))
            .map(|(addr, peer)| {
                let tier = (
                    Reverse(peer.hint & FAST),
                    Reverse(peer.hint & SEED),
                    peer.demoted,
                    Reverse(peer.last_good),
                    peer.failures,
                    Reverse(peer.hint & CLAIMED),
                );
                let class = peer.origin.class();
                ((tier, 0, class, self.salt.hash_one(addr)), *addr)
            })
            .collect();
        peers.sort_unstable();
        // The n-th peer of a class within its tier goes at slot n * stride.
        let mut seen = [0; CLASS_STRIDE.len()];
        for i in 0..peers.len() {
            if i > 0 && peers[i].0.0 != peers[i - 1].0.0 {
                seen = [0; CLASS_STRIDE.len()];
            }
            let key = &mut peers[i].0;
            seen[key.2] += 1;
            key.1 = seen[key.2] * CLASS_STRIDE[key.2];
        }
        peers.sort_unstable();
        peers.into_iter().map(|(_, addr)| addr).collect()
    }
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
