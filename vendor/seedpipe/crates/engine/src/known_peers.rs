//! Peers that held a connection, remembered per torrent across restarts so a
//! fresh start (the TV app is often killed in the background) dials them first
//! instead of waiting on trackers and the DHT.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use crate::Id20;

/// Most peers remembered per torrent.
pub(crate) const KNOWN_PEERS: usize = 50;

/// The store key for a torrent's known peers.
pub(crate) fn key(info_hash: &Id20) -> String {
    format!("peers/{}", info_hash.as_string())
}

/// Recently good peers, most recent first.
#[derive(Debug, Default)]
pub(crate) struct KnownPeers {
    peers: VecDeque<SocketAddr>,
    changed: bool,
}

impl KnownPeers {
    pub(crate) fn decode(bytes: &[u8]) -> Self {
        let mut peers = VecDeque::new();
        let mut rest = bytes;
        while let Some((&kind, tail)) = rest.split_first() {
            let len = match kind {
                4 => 4,
                6 => 16,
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
            let addr = SocketAddr::new(ip, port);
            if peers.len() < KNOWN_PEERS && !peers.contains(&addr) {
                peers.push_back(addr);
            }
            rest = tail;
        }
        Self {
            peers,
            changed: false,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.peers.len() * 7);
        for addr in &self.peers {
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
        out
    }

    /// Most recent first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.peers.iter().copied()
    }

    pub(crate) fn contains(&self, addr: SocketAddr) -> bool {
        self.peers.contains(&addr)
    }

    /// `addr` held a connection: move it to the front.
    pub(crate) fn note(&mut self, addr: SocketAddr) {
        if self.peers.front() == Some(&addr) {
            return;
        }
        self.peers.retain(|known| *known != addr);
        self.peers.push_front(addr);
        self.peers.truncate(KNOWN_PEERS);
        self.changed = true;
    }

    /// Whether `addr` was known.
    pub(crate) fn forget(&mut self, addr: SocketAddr) -> bool {
        let before = self.peers.len();
        self.peers.retain(|known| *known != addr);
        let removed = self.peers.len() != before;
        self.changed |= removed;
        removed
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(SocketAddr) -> bool) {
        let before = self.peers.len();
        self.peers.retain(|known| keep(*known));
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
        known.note(v4);
        known.note(v6);
        known.note(v4);
        assert!(known.take_changed());
        assert!(!known.take_changed());
        let back = KnownPeers::decode(&known.encode());
        assert_eq!(back.iter().collect::<Vec<_>>(), vec![v4, v6]);
        for port in 0..(KNOWN_PEERS as u16 + 10) {
            known.note(SocketAddr::new(v4.ip(), 1000 + port));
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
        known.note("198.51.100.1:1".parse().unwrap());
        known.note("198.51.100.2:2".parse().unwrap());
        let bytes = known.encode();
        assert_eq!(
            KnownPeers::decode(&bytes[..bytes.len() - 1]).iter().count(),
            1
        );
        assert_eq!(KnownPeers::decode(&[]).iter().count(), 0);
    }
}
