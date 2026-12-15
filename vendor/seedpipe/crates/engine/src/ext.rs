//! The BEP 10 extension side of a torrent's peer sessions: our extended
//! handshake, peer exchange in and out (BEP 11) and serving the info dictionary
//! (BEP 9).
//!
//! A private torrent (BEP 27) offers no PEX: its peers come from its trackers
//! only. BEP 27 limits peer sources, not BEP 9, so its connected peers can still
//! fetch the info dictionary (a magnet with the tracker's passkey needs it).

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use librqbit_bencode::{ByteBuf, ByteBufOwned};
use seedpipe_discovery::is_local;
use seedpipe_wire::{
    ExtendedHello, Message,
    extended::{
        ExtendedMessage,
        ut_metadata::{UtMetadata, UtMetadataData},
        ut_pex::UtPex,
    },
};
use tokio::sync::mpsc;

use crate::{lock, meta::Meta, outbox::UPLOAD_QUEUE_MAX};

/// Peers in one PEX message, added and dropped each (BEP 11).
const PEX_MAX: usize = 50;
/// The first PEX message to a peer goes this long after its extended handshake
/// (its own peers have had a moment to connect), then one every [`PEX_EVERY`].
pub(crate) const PEX_FIRST: Duration = Duration::from_secs(2);
pub(crate) const PEX_EVERY: Duration = Duration::from_secs(60);
/// PEX from one peer sooner than this after its last is ignored: BEP 11 asks
/// for at most one a minute, and a flood must not fill the peer book.
pub(crate) const PEX_MIN_GAP: Duration = Duration::from_secs(30);
/// Metadata requests one peer may have waiting; more are dropped unanswered.
pub(crate) const METADATA_QUEUE: u8 = 4;
/// Peers learned over PEX waiting for the connector; more are dropped.
const LEARNED_QUEUE: usize = 256;
/// BEP 9 metadata piece size.
const METADATA_PIECE: usize = 16 << 10;
/// Our name in the extended handshake (BEP 10 `v`), built once.
static CLIENT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("seedpipe {}", seedpipe_types::build::VERSION));

/// One torrent's view of its swarm, shared by its peer sessions.
pub(crate) struct Swarm {
    meta: Arc<Meta>,
    /// Our listening port (0: outbound only).
    port: u16,
    /// Addresses others can dial our connected peers at, by session epoch: what
    /// PEX tells. Outbound peers are listed by the address we dialed, inbound ones
    /// once their extended handshake names their port.
    live: Mutex<HashMap<u64, SocketAddr>>,
    /// Peers other peers named (with their PEX seed flag), for the connector
    /// to vet and dial.
    learned: mpsc::Sender<(SocketAddr, bool)>,
}

impl Swarm {
    pub fn new(meta: Arc<Meta>, port: u16) -> (Arc<Self>, mpsc::Receiver<(SocketAddr, bool)>) {
        let (learned, rx) = mpsc::channel(LEARNED_QUEUE);
        let swarm = Self {
            meta,
            port,
            live: Mutex::default(),
            learned,
        };
        (Arc::new(swarm), rx)
    }

    /// A swarm whose learned peers go nowhere (an actor built without one).
    pub fn detached(meta: Arc<Meta>) -> Arc<Self> {
        Self::new(meta, 0).0
    }

    pub fn private(&self) -> bool {
        self.meta.private
    }

    /// Append our extended handshake.
    pub fn hello(&self, out: &mut Vec<u8>) {
        ExtendedHello {
            metadata_size: u32::try_from(self.meta.info_bytes.len()).ok(),
            pex: !self.private(),
            port: self.port,
            reqq: UPLOAD_QUEUE_MAX as u32,
            client: &CLIENT,
        }
        .encode(out);
    }

    /// The peer of session `epoch` can be dialed at `addr`.
    pub fn list(&self, epoch: u64, addr: SocketAddr) {
        lock(&self.live).insert(epoch, addr);
    }

    pub fn unlist(&self, epoch: u64) {
        lock(&self.live).remove(&epoch);
    }

    /// Hand peers a PEX message named, with their seed flags, to the connector
    /// (never for a private torrent). A full queue drops them.
    pub fn learn(&self, peers: &[(SocketAddr, bool)]) {
        if self.private() {
            return;
        }
        for &peer in peers {
            if self.learned.try_send(peer).is_err() {
                break;
            }
        }
    }

    /// The next PEX message for the peer of session `epoch` at `to`, given what
    /// it was told before (`sent`, updated). `None`: nothing changed. Loopback and
    /// link-local peers are told only to peers on this host or link.
    pub fn pex(
        &self,
        epoch: u64,
        to: SocketAddr,
        sent: &mut HashSet<SocketAddr>,
    ) -> Option<UtPex<ByteBufOwned>> {
        if self.private() {
            return None;
        }
        let near = is_local(to.ip());
        let live: Vec<SocketAddr> = lock(&self.live)
            .iter()
            .filter(|&(&e, &a)| e != epoch && a != to && (near || !is_local(a.ip())))
            .map(|(_, &a)| a)
            .collect();
        let (added, dropped) = round(&live, sent);
        (!added.is_empty() || !dropped.is_empty())
            .then(|| UtPex::from_addrs(added.into_iter(), dropped.into_iter()))
    }

    /// The answer to a request for metadata piece `piece`: the piece, or a reject
    /// when it is out of range.
    pub fn metadata(&self, piece: u32) -> Message<'_> {
        let info = &self.meta.info_bytes;
        let start = (piece as usize).saturating_mul(METADATA_PIECE);
        let reply = match u32::try_from(info.len()) {
            Ok(total) if start < info.len() => {
                let end = (start + METADATA_PIECE).min(info.len());
                UtMetadata::Data(UtMetadataData::from_bytes(
                    piece,
                    total,
                    ByteBuf(&info[start..end]),
                ))
            }
            _ => UtMetadata::Reject(piece),
        };
        Message::Extended(ExtendedMessage::UtMetadata(reply))
    }
}

/// One PEX round toward a peer: the addresses in `live` it was not told about,
/// and those it was told about that left, at most [`PEX_MAX`] each. `sent`
/// becomes what the peer knows; what did not fit goes in a later round.
fn round(
    live: &[SocketAddr],
    sent: &mut HashSet<SocketAddr>,
) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
    let now: HashSet<SocketAddr> = live.iter().copied().collect();
    let dropped: Vec<SocketAddr> = sent
        .iter()
        .filter(|a| !now.contains(a))
        .take(PEX_MAX)
        .copied()
        .collect();
    for a in &dropped {
        sent.remove(a);
    }
    let added: Vec<SocketAddr> = live
        .iter()
        .filter(|a| !sent.contains(a))
        .take(PEX_MAX)
        .copied()
        .collect();
    sent.extend(added.iter().copied());
    (added, dropped)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn addr(n: u32) -> SocketAddr {
        SocketAddr::from((std::net::Ipv4Addr::from(0xC633_6400 + n), 6881))
    }

    #[test]
    fn a_round_tells_what_changed_fifty_at_a_time() {
        let mut sent = HashSet::new();
        let live: Vec<SocketAddr> = (0..70).map(addr).collect();
        let (added, dropped) = round(&live, &mut sent);
        assert_eq!((added.len(), dropped.len()), (50, 0));
        let (added, _) = round(&live, &mut sent);
        assert_eq!(added.len(), 20, "the rest next round");
        assert_eq!(round(&live, &mut sent), (vec![], vec![]));
        let (added, dropped) = round(&live[10..], &mut sent);
        assert!(added.is_empty());
        assert_eq!(dropped.len(), 10);
        assert_eq!(sent.len(), 60);
    }

    fn fixture(private: bool) -> Arc<Meta> {
        // One 40 KiB file in a single piece: the info dictionary spans 2 pieces of 16 KiB
        // only through its name, so pad the name.
        let name = "n".repeat(20_000);
        let mut info = format!(
            "d6:lengthi40960e4:name{}:{name}12:piece lengthi65536e6:pieces20:",
            name.len()
        )
        .into_bytes();
        info.extend_from_slice(&[0; 20]);
        if private {
            info.extend_from_slice(b"7:privatei1e");
        }
        info.push(b'e');
        let mut h = <librqbit_sha1_wrapper::Sha1 as librqbit_sha1_wrapper::ISha1>::new();
        librqbit_sha1_wrapper::ISha1::update(&mut h, &info);
        let ih = seedpipe_wire::Id20::new(librqbit_sha1_wrapper::ISha1::finish(h));
        Arc::new(Meta::from_info(ih, &info, vec![]).unwrap())
    }

    #[test]
    fn metadata_pieces_and_rejects() {
        let meta = fixture(false);
        let swarm = Swarm::detached(meta.clone());
        let len = meta.info_bytes.len();
        let Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Data(d))) = swarm.metadata(1)
        else {
            panic!("expected data")
        };
        assert_eq!((d.piece(), d.len()), (1, len - METADATA_PIECE));
        let mut got = vec![0; d.len()];
        d.copy_to_slice(&mut got);
        assert_eq!(got, meta.info_bytes[METADATA_PIECE..]);
        assert!(matches!(
            swarm.metadata(2),
            Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Reject(2)))
        ));
        assert!(matches!(
            swarm.metadata(u32::MAX),
            Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Reject(_)))
        ));
    }

    /// BEP 27: nothing of a private torrent leaves or arrives over PEX; its
    /// info dictionary is still served (BEP 27 does not cover BEP 9).
    #[tokio::test]
    async fn a_private_swarm_exchanges_no_peers() {
        let (swarm, mut learned) = Swarm::new(fixture(true), 6881);
        swarm.list(1, addr(1));
        let mut sent = HashSet::new();
        assert!(swarm.pex(2, addr(2), &mut sent).is_none());
        swarm.learn(&[(addr(3), true)]);
        assert!(learned.try_recv().is_err());
        assert!(matches!(
            swarm.metadata(0),
            Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Data(_)))
        ));
        let mut hello = Vec::new();
        swarm.hello(&mut hello);
        assert!(!hello.windows(6).any(|w| w == b"ut_pex"));
        assert!(hello.windows(11).any(|w| w == b"ut_metadata"));
    }

    #[tokio::test]
    async fn pex_skips_the_recipient_and_keeps_local_peers_local() {
        let (swarm, mut learned) = Swarm::new(fixture(false), 0);
        let lan: SocketAddr = "127.0.0.1:7000".parse().unwrap();
        swarm.list(1, addr(1));
        swarm.list(2, lan);
        swarm.list(3, addr(3));
        let mut sent = HashSet::new();
        let pex = swarm.pex(3, addr(3), &mut sent).unwrap();
        let told: Vec<SocketAddr> = pex.as_borrowed().added_peers().map(|p| p.addr).collect();
        assert_eq!(told, [addr(1)]);
        let mut near = HashSet::new();
        let pex = swarm
            .pex(9, "127.0.0.1:9".parse().unwrap(), &mut near)
            .unwrap();
        assert_eq!(pex.as_borrowed().added_peers().count(), 3);
        swarm.unlist(1);
        let pex = swarm.pex(3, addr(3), &mut sent).unwrap();
        let gone: Vec<SocketAddr> = pex.as_borrowed().dropped_peers().map(|p| p.addr).collect();
        assert_eq!(gone, [addr(1)]);
        swarm.learn(&[(addr(7), true), (addr(8), false)]);
        assert_eq!(learned.try_recv().unwrap(), (addr(7), true));
        assert_eq!(learned.try_recv().unwrap(), (addr(8), false));
    }
}
