//! Peers that held a connection, remembered per torrent across restarts so a
//! fresh start (the TV app is often killed in the background) dials them first
//! instead of waiting on trackers and the DHT.
//!
//! Saved as one entry per peer, most recent first: `4` and 4 address bytes or
//! `6` and 16, then the port (big endian). When any peer has a [`Route`], a
//! `0` byte and one route byte per entry follow: a reader that knows only the
//! entries stops at the `0`, so older builds read the peers and skip the routes.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use crate::Id20;
use seedpipe_wire::Route;

/// Most peers remembered per torrent.
pub(crate) const KNOWN_PEERS: usize = 50;

/// The store key for a torrent's known peers.
pub(crate) fn key(info_hash: &Id20) -> String {
    format!("peers/{}", info_hash.as_string())
}

/// Starts the routes after the entries.
const ROUTES: u8 = 0;

/// Recently good peers, most recent first, with how each last connected.
#[derive(Debug, Default)]
pub(crate) struct KnownPeers {
    peers: VecDeque<(SocketAddr, Route)>,
    changed: bool,
}

impl KnownPeers {
    pub(crate) fn decode(bytes: &[u8]) -> Self {
        let mut entries = Vec::new();
        let mut rest = bytes;
        while let Some((&kind, tail)) = rest.split_first() {
            let len = match kind {
                4 => 4,
                6 => 16,
                ROUTES => {
                    // One per entry; a short tail leaves the rest unknown.
                    for (entry, &bits) in entries.iter_mut().zip(tail) {
                        let (_, route): &mut (SocketAddr, Route) = entry;
                        *route = Route::from_bits(bits);
                    }
                    break;
                }
                _ => break,
            };
            let Some((addr, tail)) = tail.split_at_checked(len + 2) else {
                break;
            };
            let ip = match len {
                4 => IpAddr::V4(Ipv4Addr::from(
                    <[u8; 4]>::try_from(&addr[..4]).unwrap_or_default(),
                )),
                _ => IpAddr::V6(Ipv6Addr::from(
                    <[u8; 16]>::try_from(&addr[..16]).unwrap_or_default(),
                )),
            };
            let port = u16::from_be_bytes([addr[len], addr[len + 1]]);
            entries.push((SocketAddr::new(ip, port), Route::default()));
            rest = tail;
        }
        let mut peers = VecDeque::new();
        for (addr, route) in entries {
            if peers.len() < KNOWN_PEERS && !peers.iter().any(|(known, _)| *known == addr) {
                peers.push_back((addr, route));
            }
        }
        Self {
            peers,
            changed: false,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.peers.len() * 8 + 1);
        for (addr, _) in &self.peers {
            match addr.ip() {
                IpAddr::V4(ip) => {
                    out.push(4);
                    out.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    out.push(6);
                    out.extend_from_slice(&ip.octets());
                }
            }
            out.extend_from_slice(&addr.port().to_be_bytes());
        }
        if self
            .peers
            .iter()
            .any(|(_, route)| *route != Route::default())
        {
            out.push(ROUTES);
            out.extend(self.peers.iter().map(|(_, route)| route.to_bits()));
        }
        out
    }

    /// Most recent first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.peers.iter().map(|(addr, _)| *addr)
    }

    pub(crate) fn contains(&self, addr: SocketAddr) -> bool {
        self.peers.iter().any(|(known, _)| *known == addr)
    }

    /// How `addr` last connected ([`Route::default`] if not known).
    pub(crate) fn route(&self, addr: SocketAddr) -> Route {
        let known = self.peers.iter().find(|(known, _)| *known == addr);
        known.map_or(Route::default(), |(_, route)| *route)
    }

    /// `addr` held a connection, made as `route` says: move it to the front.
    pub(crate) fn note(&mut self, addr: SocketAddr, route: Route) {
        if self.peers.front() == Some(&(addr, route)) {
            return;
        }
        self.peers.retain(|(known, _)| *known != addr);
        self.peers.push_front((addr, route));
        self.peers.truncate(KNOWN_PEERS);
        self.changed = true;
    }

    /// A dial to a known `addr` connected as `route` says; an unknown one
    /// stays unknown.
    pub(crate) fn set_route(&mut self, addr: SocketAddr, route: Route) {
        if let Some((_, known)) = self.peers.iter_mut().find(|(known, _)| *known == addr)
            && *known != route
        {
            *known = route;
            self.changed = true;
        }
    }

    /// Whether `addr` was known.
    pub(crate) fn forget(&mut self, addr: SocketAddr) -> bool {
        let before = self.peers.len();
        self.peers.retain(|(known, _)| *known != addr);
        let removed = self.peers.len() != before;
        self.changed |= removed;
        removed
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(SocketAddr) -> bool) {
        let before = self.peers.len();
        self.peers.retain(|(known, _)| keep(*known));
        self.changed |= self.peers.len() != before;
    }

    /// A save failed: try again next time.
    pub(crate) fn mark_changed(&mut self) {
        self.changed = true;
    }

    /// Whether anything changed since the last call.
    pub(crate) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_most_recent_first_and_bounded() {
        let mut known = KnownPeers::default();
        let v4: SocketAddr = "203.0.113.7:6881".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:51413".parse().unwrap();
        known.note(v4, Route::default());
        known.note(v6, Route::default());
        known.note(v4, Route::default());
        assert!(known.take_changed());
        assert!(!known.take_changed());
        let back = KnownPeers::decode(&known.encode());
        assert_eq!(back.iter().collect::<Vec<_>>(), vec![v4, v6]);
        for port in 0..(KNOWN_PEERS as u16 + 10) {
            known.note(SocketAddr::new(v4.ip(), 1000 + port), Route::default());
        }
        assert_eq!(
            KnownPeers::decode(&known.encode()).iter().count(),
            KNOWN_PEERS
        );
        known.forget(SocketAddr::new(v4.ip(), 1000 + KNOWN_PEERS as u16 + 9));
        assert!(known.take_changed());
    }

    #[test]
    fn garbage_and_truncation_decode_to_what_is_whole() {
        assert_eq!(KnownPeers::decode(&[9, 1, 2]).iter().count(), 0);
        let mut known = KnownPeers::default();
        known.note("198.51.100.1:1".parse().unwrap(), Route::default());
        known.note("198.51.100.2:2".parse().unwrap(), Route::default());
        let bytes = known.encode();
        assert_eq!(
            KnownPeers::decode(&bytes[..bytes.len() - 1]).iter().count(),
            1
        );
        assert_eq!(KnownPeers::decode(&[]).iter().count(), 0);
    }

    /// Routes ride after the entries: the same peers decode with or without
    /// them, a build that knows only entries stops at the routes, and a file
    /// without routes (an older build's) is written byte for byte as before.
    #[test]
    fn routes_are_an_additive_tail() {
        let a: SocketAddr = "203.0.113.7:6881".parse().unwrap();
        let b: SocketAddr = "[2001:db8::1]:51413".parse().unwrap();
        let mut known = KnownPeers::default();
        known.note(b, Route::default());
        known.note(a, Route::default());
        let plain = known.encode();
        assert_eq!(plain.len(), 7 + 19, "no routes, no tail");
        assert_eq!(KnownPeers::decode(&plain).route(a), Route::default());

        let utp = Route::new(false, true);
        known.set_route(b, utp);
        assert!(known.take_changed());
        known.set_route(b, utp);
        assert!(!known.take_changed(), "unchanged");
        known.set_route("198.51.100.9:1".parse().unwrap(), utp);
        assert_eq!(known.iter().count(), 2, "unknown stays unknown");
        let with_routes = known.encode();
        assert_eq!(with_routes[..plain.len()], plain[..]);
        assert_eq!(with_routes[plain.len()..], [ROUTES, 0, utp.to_bits()]);
        let back = KnownPeers::decode(&with_routes);
        assert_eq!(back.iter().collect::<Vec<_>>(), [a, b]);
        assert_eq!((back.route(a), back.route(b)), (Route::default(), utp));
        // A short tail: what is there applies.
        let short = KnownPeers::decode(&with_routes[..with_routes.len() - 1]);
        assert_eq!(
            (short.iter().count(), short.route(b)),
            (2, Route::default())
        );

        // Noting keeps the route it is given, and moves the peer to the front.
        known.note(b, Route::new(true, true));
        assert_eq!(known.iter().next(), Some(b));
        assert_eq!(known.route(b), Route::new(true, true));
    }
}
